---
description: "rtpbridge endpoint commands for WebRTC and plain RTP/SRTP: offer/answer, ICE restart, re-INVITE, lifecycle, state transitions, and codec negotiation."
---

# Endpoints

Endpoint commands are grouped by transport:
- `endpoint.webrtc.*` for WebRTC offer/answer and ICE operations
- `endpoint.rtp.*` for plain RTP/SRTP signaling and re-INVITE flows
- generic `endpoint.*` for cross-transport lifecycle operations

Compatibility aliases are also supported:
- `endpoint.create_from_offer` auto-detects WebRTC vs plain RTP/SRTP from SDP.
- `endpoint.create_offer` uses `params.type` (`"webrtc"` or `"rtp"`).
- `endpoint.accept_answer` dispatches by endpoint type.
- `endpoint.accept_offer` and `endpoint.ice_restart` are WebRTC aliases.
- `endpoint.srtp_rekey` is an RTP/SRTP alias.

## WebRTC Commands

### endpoint.webrtc.create_from_offer

Create a WebRTC endpoint from a remote WebRTC SDP offer.

```json
{
  "id": "1",
  "method": "endpoint.webrtc.create_from_offer",
  "params": {
    "sdp": "v=0\r\no=...",
    "direction": "sendrecv"
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `sdp` | string | required | Remote SDP offer |
| `direction` | string | `"sendrecv"` | `"sendrecv"`, `"recvonly"`, `"sendonly"`, or `"inactive"` |

**Response:**
```json
{"id":"1","result":{"endpoint_id":"...","sdp_answer":"v=0\r\no=..."}}
```

### endpoint.webrtc.create_offer

Create a new WebRTC endpoint and generate an SDP offer to send to the remote peer.

```json
{
  "id": "2",
  "method": "endpoint.webrtc.create_offer",
  "params": {
    "direction": "sendrecv"
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `direction` | string | `"sendrecv"` | `"sendrecv"`, `"recvonly"`, `"sendonly"`, or `"inactive"` |

**Response:**
```json
{"id":"2","result":{"endpoint_id":"...","sdp_offer":"v=0\r\no=..."}}
```

### endpoint.webrtc.accept_answer

Accept a remote SDP answer for an endpoint created with `endpoint.webrtc.create_offer`.

```json
{
  "id": "3w",
  "method": "endpoint.webrtc.accept_answer",
  "params": {
    "endpoint_id": "...",
    "sdp": "v=0\r\no=...",
    "offer_generation": 2
  }
}
```

`offer_generation` (optional) is the generation returned by the `ice_restart` whose offer this answer responds to. When present, the answer is **rejected** unless it matches the endpoint's current pending offer generation — this prevents an answer for a superseded offer from being applied to a newer one (which would diverge ICE credentials and silently kill media). Omit it for the initial answer (no overlap risk). The generation is checked before the SDP is parsed, so a mismatch leaves the pending offer untouched and a correct retry can still be applied.

The remote DTLS fingerprint is the WebRTC peer identity for an endpoint. After
the first accepted SDP, later answers for the same endpoint must advertise the
same fingerprint. A changed fingerprint means the caller is trying to attach a
different PeerConnection; rtpbridge rejects that answer. Create/replace the
WebRTC endpoint instead of using ICE restart for that case.

**Response:**
```json
{"id":"3w","result":{}}
```

### endpoint.webrtc.accept_offer

Accept a remote SDP offer for an existing WebRTC endpoint and return an SDP answer.
Use this for remote-initiated re-negotiation, including remote ICE restarts.
The remote DTLS fingerprint must match the endpoint's existing peer identity; a
changed fingerprint requires a new/replacement endpoint.

```json
{
  "id": "3b",
  "method": "endpoint.webrtc.accept_offer",
  "params": {
    "endpoint_id": "...",
    "sdp": "v=0\r\no=..."
  }
}
```

**Response:**
```json
{"id":"3b","result":{"sdp_answer":"v=0\r\no=..."}}
```

### endpoint.webrtc.ice_restart

Perform an ICE restart on a WebRTC endpoint. Returns a new SDP offer with fresh ICE credentials. Deliver this to the remote peer and feed back their answer via `endpoint.webrtc.accept_answer`.
This is an ICE/path recovery operation on the existing WebRTC endpoint; it is
not a PeerConnection replacement. The peer must answer with the same DTLS
fingerprint it used when the endpoint was established.

```json
{"id":"5","method":"endpoint.webrtc.ice_restart","params":{"endpoint_id":"..."}}
```

**Response:**
```json
{"id":"5","result":{"sdp_offer":"v=0\r\no=...","offer_generation":2}}
```

`offer_generation` is a monotonic per-endpoint counter (incremented on each ICE restart). Echo it back as `offer_generation` on the matching `accept_answer` so a stale answer for a superseded offer is rejected — see `endpoint.webrtc.accept_answer`.

**Single outstanding offer per endpoint.** The underlying WebRTC engine keeps only one pending offer per peer connection. An `ice_restart` (or `create_offer`) issued while a prior offer is still unanswered would discard that offer; a later answer to it would then apply against the newer offer, diverging the two peers' ICE credentials so no candidate pair validates and media silently dies (no error event, only an eventual `endpoint.media_timeout`, recoverable only by tearing the call down). To prevent that, `ice_restart` **rejects with an error when the endpoint already has an unanswered offer** — the caller must submit the outstanding answer (via `accept_answer`) before requesting another restart. Callers must therefore serialize the restart→answer cycle per endpoint and coalesce concurrent restart requests for the same endpoint. Each rejected request increments `rtpbridge_webrtc_ice_restart_conflicts`.

#### ICE Restart Workflow

1. Detect degradation via `endpoint.state_changed` (`disconnected`)
2. Call `endpoint.webrtc.ice_restart`
3. Send returned offer to peer via signaling
4. Receive peer answer and submit via `endpoint.webrtc.accept_answer`
5. Monitor for `endpoint.state_changed` back to `connected`

```json
// Step 2
{"id":"5","method":"endpoint.webrtc.ice_restart","params":{"endpoint_id":"ep-abc"}}
{"id":"5","result":{"sdp_offer":"v=0\r\no=...","offer_generation":2}}

// Step 4 — echo the offer_generation from step 2
{"id":"6","method":"endpoint.webrtc.accept_answer","params":{"endpoint_id":"ep-abc","sdp":"v=0\r\n...","offer_generation":2}}
{"id":"6","result":{}}
```

**Failure scenarios:**
- If the remote peer is unreachable, ICE will time out and the endpoint remains `disconnected`
- If the endpoint was removed, the request returns `ENDPOINT_ERROR`
- Overlapping rapid ICE restarts are rejected while a prior restart offer is still unanswered. Serialize the restart-to-answer cycle per endpoint.

## RTP Commands

Plain RTP/SRTP commands accept `symmetric_rtp` to select the remote tuple policy.
Creation defaults to `true`, retaining NAT latching and the first-inbound guard
for private SDP destinations. `false` asserts that the remote SDP is authored by
a trusted media server: sending starts immediately and both RTP and RTCP sources
must match their exact SDP tuples, with no NAT latching. Require the
`trusted_rtp_peer` capability from `server.info` before opting in. This parameter
also works on the generic RTP aliases and is rejected when `false` selects WebRTC.

On `endpoint.rtp.accept_answer` and `endpoint.rtp.reinvite` the flag is optional:
omitting it preserves the endpoint's current policy; supplying it changes policy
only after the new SDP is successfully accepted. Supply `true` when replacing a
trusted peer with an ordinary phone or carrier. Direction resets do not change
policy, and no mode fabricates inbound SSRC or RTCP state.

### endpoint.rtp.create_from_offer

Create a plain RTP endpoint from a remote RTP/SRTP SDP offer.

```json
{
  "id": "1r",
  "method": "endpoint.rtp.create_from_offer",
  "params": {
    "sdp": "v=0\r\no=...",
    "direction": "sendrecv"
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `sdp` | string | required | Remote SDP offer |
| `direction` | string | `"sendrecv"` | `"sendrecv"`, `"recvonly"`, `"sendonly"`, or `"inactive"` |
| `symmetric_rtp` | bool | `true` | Use NAT tuple latching; `false` pins trusted SDP tuples and permits sending first |

**Response:**
```json
{"id":"1r","result":{"endpoint_id":"...","sdp_answer":"v=0\r\no=..."}}
```

### endpoint.rtp.create_offer

Create a new plain RTP endpoint and generate an SDP offer.

```json
{
  "id": "2r",
  "method": "endpoint.rtp.create_offer",
  "params": {
    "direction": "sendrecv",
    "srtp": false,
    "srtp_optional": true,
    "codecs": ["pcmu", "opus"]
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `direction` | string | `"sendrecv"` | `"sendrecv"`, `"recvonly"`, `"sendonly"`, or `"inactive"` |
| `srtp` | bool | `false` | Require SRTP by offering `RTP/SAVP` with `a=crypto` |
| `srtp_optional` | bool | `false` | Offer opportunistic SRTP (RFC 8643) using `RTP/AVP` with `a=crypto`; the answer may select SRTP or plain RTP. Mutually exclusive with `srtp` |
| `codecs` | string[] | all | Preferred codec order |
| `symmetric_rtp` | bool | `true` | Use NAT tuple latching; `false` pins trusted SDP tuples and permits sending first |

**Response:**
```json
{"id":"2r","result":{"endpoint_id":"...","sdp_offer":"v=0\r\no=..."}}
```

### endpoint.rtp.accept_answer

Accept a remote SDP answer for an endpoint created with `endpoint.rtp.create_offer`.

```json
{
  "id": "3r",
  "method": "endpoint.rtp.accept_answer",
  "params": {
    "endpoint_id": "...",
    "sdp": "v=0\r\no=..."
  }
}
```

`symmetric_rtp` (optional bool) changes the tuple policy with the accepted
answer; omit it to preserve the current policy.

**Response:**
```json
{"id":"3r","result":{}}
```

### endpoint.rtp.reinvite

Update an RTP endpoint from a re-INVITE SDP body while retaining the established audio encoding.
The offered payload mapping and remote receive constraints are renegotiated for that encoding;
codec reordering cannot switch the call to a different encoding. Removing that encoding or
requiring unsupported packetization rejects the command before changing endpoint state.
Reassigning an active recognized payload type to another encoding or event mapping also rejects.
The answer advertises local receive capabilities, never the peer's Opus `fmtp` or vendor extensions.

```json
{
  "id": "5",
  "method": "endpoint.rtp.reinvite",
  "params": {
    "endpoint_id": "...",
    "sdp": "v=0\r\no=..."
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `endpoint_id` | string | required | Endpoint to update |
| `sdp` | string | required | Re-INVITE SDP body |
| `symmetric_rtp` | bool | current mode | Change the tuple policy with the accepted SDP |

**Response:**
```json
{"id":"5","result":{"sdp_answer":"v=0\r\no=rtpbridge ..."}}
```

**What it updates:**
- Remote RTP/RTCP addresses (`rtcp-mux` and `a=rtcp:` aware)
- SRTP RX key (if changed) with 5-second dual-context transition
- Audio payload mapping and remote receive constraints for the retained encoding
- Telephone-event payload mapping and clock
- Remote SSRC tracker (relearned from next inbound packet)

**What it does NOT update:**
- The selected audio encoding and its clock rate
- Local Opus receive capabilities
- SRTP/SRTCP RX replay/sequence state when the key is unchanged
- Outbound SRTP/SRTCP state

Only supported on RTP endpoints.

### endpoint.rtp.srtp_rekey

Initiate an SDES SRTP rekey on a plain RTP endpoint. Not applicable to WebRTC endpoints.

```json
{"id":"6","method":"endpoint.rtp.srtp_rekey","params":{"endpoint_id":"..."}}
```

**Response:**
```json
{"id":"6","result":{"sdp":"v=0\r\no=..."}}
```

## Generic Endpoint Commands

### endpoint.create_tone

Create a send-only generated tone endpoint. Tone endpoints produce PCMU audio at 8 kHz and do not receive media.

```json
{
  "id": "tone-1",
  "method": "endpoint.create_tone",
  "params": {
    "tone": "beep",
    "duration_ms": 1000
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `tone` | string | required | `"ringback"`, `"ringing"`, `"busy"`, `"beep"`, `"sine"`, or `"silence"` |
| `frequency` | number | tone default | Custom frequency for `"sine"`; must be 20-20000 Hz when provided |
| `duration_ms` | u64 or null | `null` | Stop automatically after this duration; `null` means play until removed |

**Response:**
```json
{"id":"tone-1","result":{"endpoint_id":"...","tone":"beep"}}
```

When a duration-limited tone finishes, rtpbridge emits `endpoint.tone.finished`.

`silence` produces zero-filled audio on the ordinary 20 ms tone clock, encoded into each receiving
endpoint's negotiated codec by normal routing. It keeps RTP flowing during recording or other
listening phases without audible output. The control application owns its lifetime: omit
`duration_ms` to keep it active until `endpoint.remove` or session destruction. It does not alter
incoming VAD or enable automatic idle audio on other endpoints. A full-session recording includes
the generator as another source; use an endpoint-specific recording to capture only the listening party.

### endpoint.create_websocket

Create a raw PCM WebSocket audio endpoint. See [WebSocket audio endpoint](./websocket.md) for the audio-plane URL, wire format, and lifecycle events.

### endpoint.update_direction

Change endpoint direction policy in the routing table.

- Explicit directions (`sendrecv`, `sendonly`, `recvonly`, `inactive`) set a manual override.
- `auto` clears the manual override.

WebRTC sender identity on activation and resumption follows the
[sender epoch invariant](../guide/architecture.md#sans-i-o-webrtc-str0m).

**Direction convention (peer-perspective).** Endpoint direction is expressed from
the *peer's* point of view — identical to the SDP `a=` attribute the peer
negotiated — and is the single convention used across the whole media plane
(routing, file/tone sources, listen/spy sinks):

| Direction  | Meaning (peer's view) | Routing role |
|------------|-----------------------|--------------|
| `sendonly` | peer sends, won't receive | **source** — rtpbridge receives from the peer and forwards; does NOT transmit to the peer |
| `recvonly` | peer receives, won't send | **destination** — rtpbridge transmits to the peer; does NOT forward the peer's inbound |
| `sendrecv` | both | source + destination |
| `inactive` | neither | isolated (no media in either direction) |

So to stop transmitting to a leg, mark it `sendonly` (or `inactive`); to fully
isolate a leg (e.g. a held party that should neither hear nor be heard), use
`inactive`. A controller's hold policy is expressed here — rtpbridge does not
infer it from `a=sendonly` alone (which per SDP would still forward the peer's
audio as a source).

```json
{
  "id": "4",
  "method": "endpoint.update_direction",
  "params": {
    "endpoint_id": "...",
    "direction": "auto"
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `endpoint_id` | string | required | Endpoint to update |
| `direction` | string | required | `"auto"`, `"sendrecv"`, `"sendonly"`, `"recvonly"`, or `"inactive"` |

**Response:**
```json
{"id":"4","result":{}}
```

Notes:
- `auto` clears manual override for RTP, WebRTC, and Bridge endpoints.
- On RTP endpoints, `auto` resumes following SDP direction from initial offer/answer and `endpoint.rtp.reinvite`.
- On WebRTC and Bridge endpoints, `auto` restores the endpoint's baseline direction.

### endpoint.remove

Remove an endpoint from the session.

```json
{"id":"7","method":"endpoint.remove","params":{"endpoint_id":"..."}}
```

**Response:**
```json
{"id":"7","result":{"removed_at_epoch_ms":1730000038000}}
```

`removed_at_epoch_ms` is captured immediately after the endpoint leaves media routing and uses the
media-host epoch clock shared with recording PCAP timestamps.

### endpoint.transfer

Transfer an endpoint from the current session to a different session. The endpoint keeps its connection (sockets, ICE, DTLS, SRTP state). Active recordings on the endpoint are stopped. File, tone, and WebSocket endpoints cannot be transferred.

```json
{
  "id": "8",
  "method": "endpoint.transfer",
  "params": {
    "endpoint_id": "...",
    "target_session_id": "..."
  }
}
```

| Param | Type | Default | Description |
|-------|------|---------|-------------|
| `endpoint_id` | string | required | Endpoint to transfer |
| `target_session_id` | string | required | Destination session UUID |

**Response:**
```json
{"id":"8","result":{"endpoint_id":"...","target_session_id":"..."}}
```

**Events:**
- Source session receives `endpoint.transferred_out`
- Target session receives `endpoint.transferred_in`

If the target session is at capacity (`max_endpoints_per_session`), the transfer fails and the endpoint is rolled back to the source session.

**Error codes:**
- `NO_SESSION` — no session bound
- `INVALID_PARAMS` — self-transfer or file, tone, or WebSocket endpoint
- `SESSION_NOT_FOUND` — target session doesn't exist
- `ENDPOINT_ERROR` — endpoint not found or extraction failed
- `TRANSFER_FAILED` — insertion into target failed (endpoint rolled back)

## Endpoint State Transitions

Endpoint state is reported in `endpoint.state_changed` events and session detail queries.

| Endpoint Type | States | Description |
|--------------|--------|-------------|
| RTP | `new` → `connected` → `disconnected` | Transitions to `connected` on first received packet |
| WebRTC | `new` → `connecting` → `connected` → `disconnected` | ICE/DTLS handshake phases |
| File (local) | `playing` → `paused` → `playing` → `finished` | Controlled via pause/resume commands |
| File (URL) | `buffering` → `playing` → `paused` → `playing` → `finished` | `buffering` until download completes |
| Tone | `playing` → `finished` | Auto-finish after optional duration |
| Bridge | `new` → `connected` | Virtual wiring endpoint for cross-session bridge |
| WebSocket | `connecting` → `connected` → `disconnected` | Raw PCM audio socket endpoint; auto-removed if dial-in times out |

## Plain RTP and SRTP negotiation validation

Initial and re-INVITE answers include `a=rtcp-mux` only when the selected offered
audio section includes it. Otherwise the endpoint uses its separate RTP/RTCP
port pair and omits the attribute, as required by
[RFC 8035](https://www.rfc-editor.org/rfc/rfc8035.html#section-3.1).
Each accepted re-INVITE updates the endpoint's mux mode and remote RTCP
destination from that offer, including a return to separate RTP/RTCP ports.

Plain RTP/SRTP offers must contain at least one active audio media section. RTPBridge prefers a secure section with supported SDES key material over plain RTP and keeps the first section among equal choices. It returns an answer with the same media sections in the same order; every unselected section has port zero. If secure sections are offered but none has usable key material, negotiation fails rather than falling back to plain RTP. Answers to RTPBridge-originated single-section offers must contain exactly one active audio section. The selected section needs a supported RTP transport profile, a reachable configured address family, and supported codecs. Mandatory secure profiles and any supplied crypto attribute require a supported suite with a valid 30-byte SDES key; invalid negotiation returns `ENDPOINT_ERROR` without committing the new endpoint or replacing established state. Existing secure endpoints cannot silently downgrade. The `srtp` and `srtp_optional` options apply to RTPBridge-originated offers; `create_from_offer` has no require-SRTP option and accepts a plain-only offer. The explicitly requested opportunistic offer mode can accept a plain answer declining encryption.

Same-key renegotiation preserves SRTP and SRTCP replay windows and rollover counters. A peer restarting the same SSRC and packet index must negotiate a fresh key. Rekey retires the old receive keys after five seconds, including idle and RTCP-only transitions. New SSRCs use independent bounded receive state. Source changes must satisfy the [configured peer policy](../guide/configuration.md); source tuple validation for plain RTP does not provide cryptographic authentication.

## Source-aware negotiation

`server.info.capabilities` advertises `source_codec_negotiation`. On offer creation, optional
`codec_source` is tagged `{ "kind": "endpoint", "endpoint_id": "..." }` for a negotiated
RTP/WebRTC peer in the bound session, or `{ "kind": "offer", "sdp": "..." }` for the original
unanswered RTP offer. Other endpoint types and provisional endpoints are rejected.

RTP offers with this context advertise one audio codec, preferring the established source
or the source offer's formats in Opus/G722/PCMU order, then remaining formats. The result
includes `codec_candidates` for bounded call-owned fallback; `codecs: [candidate]` selects
a later candidate with the same source. Empty explicit subsets fail before port allocation.
WebRTC offers select one compatible audio codec through str0m configuration
(Opus/PCMU); G722 needs conversion. Source-free operations keep their existing defaults.

RTP `create_from_offer` accepts optional exact `codec` or `peer_endpoint_id` (mutually
exclusive). An exact codec must exist in the selected valid audio section. A peer codec
is preferred when supported, otherwise the quality ranking applies. Creation from an
offer and answer acceptance return a `codec` descriptor; offer creation returns a
provisional `codec` plus candidate list. Do not confuse an offered codec with committed
negotiation. `endpoint.codec` reads committed state without waiting for periodic stats.
Source endpoint lookup is scoped to the attached session. SIP retry policy belongs to
call control; only final 488 responses should advance candidates.

Descriptors contain `name`, `payload_type`, `clock_rate`, `channels`, remote receive
`fmtp`/`maxptime`, and locally advertised `receive_fmtp`/`receive_maxptime`. Fields without
codec-specific constraints are null. Offer results also contain `source_codec` for a
negotiated endpoint source, allowing the call owner to check that source again before
committing a winner. `endpoint.codec` takes `{ "endpoint_id": "..." }` and returns the
descriptor directly; missing, provisional, or non-conversational sources fail.

Directional Opus forwarding and conversion eligibility are defined in the
[codec reference](../reference/codecs.md#source-aware-negotiation). No control response
exposes SRTP key material outside the endpoint SDP that already owns it.
