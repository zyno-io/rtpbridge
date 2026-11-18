---
description: "The rtpbridge server.info command: hostname, version, media IPs, and other server-level metadata."
---

# Server

## server.info

Get server-level metadata.

```json
{"id":"1","method":"server.info","params":{}}
```

**Response:**
```json
{
  "id": "1",
  "result": {
    "hostname": "rtpbridge-0",
    "version": "canary-26.706.2359",
    "media_ip": ["203.0.113.5", "2001:db8::5"],
    "capabilities": ["source_codec_negotiation", "trusted_rtp_peer"]
  }
}
```

Tagged builds report `v<tag>` (with a single leading `v`). Untagged builds
report `canary-Y.Md.Hmm` from the commit timestamp in UTC.

> **Wire-format note:** `media_ip` is an **array** of the configured media-plane
> bind IPs (at most one IPv4 and one IPv6). It was a scalar string before
> dual-stack support; single-stack instances return a one-element array.

`trusted_rtp_peer` advertises support for `symmetric_rtp` on plain RTP creation,
answer acceptance, and re-INVITE commands. Require this capability before using
`symmetric_rtp: false`; older servers may ignore unknown parameters.

`server.info.max_endpoints_per_session` reports the configured per-session endpoint budget. Capability `prepared_file_playback` advertises atomic paused file preparation. The budget counts every endpoint, including files and tones.
