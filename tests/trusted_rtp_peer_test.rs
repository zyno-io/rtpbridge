mod helpers;

use serde_json::json;

use helpers::control_client::TestControlClient;
use helpers::test_server::TestServer;
use helpers::timing;

async fn fresh_control_pair(
    server: &TestServer,
    symmetric_rtp: Option<bool>,
    srtp: bool,
) -> (TestControlClient, TestControlClient, String, String) {
    let mut caller = TestControlClient::connect(&server.addr).await;
    let mut callee = TestControlClient::connect(&server.addr).await;
    caller.request_ok("session.create", json!({})).await;
    callee.request_ok("session.create", json!({})).await;
    let mut options = json!({"type": "rtp", "srtp": srtp, "codecs": ["pcmu"]});
    if let Some(value) = symmetric_rtp {
        options["symmetric_rtp"] = json!(value);
    }
    let offer = caller.request_ok("endpoint.create_offer", options).await;
    let mut options = json!({"sdp": offer["sdp_offer"]});
    if let Some(value) = symmetric_rtp {
        options["symmetric_rtp"] = json!(value);
    }
    let answer = callee
        .request_ok("endpoint.rtp.create_from_offer", options)
        .await;
    // Omitting the update flag must preserve the creation mode.
    caller
        .request_ok(
            "endpoint.rtp.accept_answer",
            json!({"endpoint_id": offer["endpoint_id"], "sdp": answer["sdp_answer"]}),
        )
        .await;
    (
        caller,
        callee,
        offer["endpoint_id"].as_str().unwrap().to_string(),
        answer["endpoint_id"].as_str().unwrap().to_string(),
    )
}

async fn packet_counts(client: &mut TestControlClient, endpoint: &str) -> (u64, u64) {
    let snapshot = client.request_ok("stats.snapshot", json!({})).await;
    let stats = snapshot["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|value| value["endpoint_id"].as_str() == Some(endpoint))
        .unwrap();
    (
        stats["inbound"]["packets"].as_u64().unwrap(),
        stats["outbound"]["packets"].as_u64().unwrap(),
    )
}

#[tokio::test]
async fn trusted_rtp_control_fresh_sessions_exchange_media_without_bootstrap() {
    let server = TestServer::start().await;
    for srtp in [false, true] {
        let (mut caller, mut callee, caller_id, callee_id) =
            fresh_control_pair(&server, Some(false), srtp).await;
        assert_eq!(packet_counts(&mut caller, &caller_id).await, (0, 0));
        assert_eq!(packet_counts(&mut callee, &callee_id).await, (0, 0));
        caller
            .request_ok("endpoint.create_tone", json!({"tone": "sine"}))
            .await;
        callee
            .request_ok("endpoint.create_tone", json!({"tone": "sine"}))
            .await;
        let deadline = tokio::time::Instant::now() + timing::scaled_ms(3000);
        loop {
            let a = packet_counts(&mut caller, &caller_id).await;
            let b = packet_counts(&mut callee, &callee_id).await;
            if a.0 >= 3 && a.1 >= 3 && b.0 >= 3 && b.1 >= 3 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "paired media did not start: caller={a:?}, callee={b:?}, srtp={srtp}"
            );
            tokio::time::sleep(timing::scaled_ms(20)).await;
        }
        caller.request_ok("session.destroy", json!({})).await;
        callee.request_ok("session.destroy", json!({})).await;
    }
}

#[tokio::test]
async fn trusted_rtp_control_default_private_sessions_keep_first_inbound_guard() {
    let server = TestServer::start().await;
    let (mut caller, mut callee, caller_id, callee_id) =
        fresh_control_pair(&server, None, false).await;
    caller
        .request_ok("endpoint.create_tone", json!({"tone": "sine"}))
        .await;
    callee
        .request_ok("endpoint.create_tone", json!({"tone": "sine"}))
        .await;
    tokio::time::sleep(timing::scaled_ms(120)).await;
    assert_eq!(packet_counts(&mut caller, &caller_id).await, (0, 0));
    assert_eq!(packet_counts(&mut callee, &callee_id).await, (0, 0));
    caller.request_ok("session.destroy", json!({})).await;
    callee.request_ok("session.destroy", json!({})).await;
}

async fn expect_receive_counts(
    client: &mut TestControlClient,
    endpoint: &str,
    accepted: u64,
    rejected: u64,
) {
    let deadline = tokio::time::Instant::now() + timing::scaled_ms(2000);
    loop {
        let snapshot = client
            .request_ok("stats.snapshot", json!({"include_diagnostics": true}))
            .await;
        let stats = snapshot["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|value| value["endpoint_id"].as_str() == Some(endpoint))
            .unwrap();
        let counts = (
            stats["inbound"]["packets"].as_u64().unwrap(),
            stats["inbound"]["rejected_source_packets"]
                .as_u64()
                .unwrap(),
        );
        if counts == (accepted, rejected) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "unexpected receive counts: {counts:?}, wanted ({accepted}, {rejected})"
        );
        tokio::time::sleep(timing::scaled_ms(20)).await;
    }
}

#[tokio::test]
async fn trusted_rtp_control_pins_real_udp_sources_across_reset_and_sdp_updates() {
    use helpers::test_rtp_peer::{TestRtpPeer, parse_rtp_addr_from_sdp};

    let server = TestServer::start().await;
    let mut client = TestControlClient::connect(&server.addr).await;
    client.request_ok("session.create", json!({})).await;
    let mut expected = TestRtpPeer::new().await;
    let mut foreign = TestRtpPeer::new().await;
    let endpoint = client
        .request_ok(
            "endpoint.create_from_offer",
            json!({"sdp": expected.make_sdp_offer(), "symmetric_rtp": false}),
        )
        .await;
    let id = endpoint["endpoint_id"].as_str().unwrap();
    let address = parse_rtp_addr_from_sdp(endpoint["sdp_answer"].as_str().unwrap()).unwrap();
    expected.set_remote(address);
    foreign.set_remote(address);
    foreign.send_pcmu(&[0xff; 160]).await;
    expect_receive_counts(&mut client, id, 0, 1).await;

    for direction in ["inactive", "sendrecv"] {
        client
            .request_ok(
                "endpoint.update_direction",
                json!({"endpoint_id": id, "direction": direction}),
            )
            .await;
    }
    foreign.send_pcmu(&[0xff; 160]).await;
    expect_receive_counts(&mut client, id, 0, 2).await;
    expected.send_pcmu(&[0xff; 160]).await;
    expect_receive_counts(&mut client, id, 1, 2).await;

    // A new trusted SDP changes the exact tuple while retaining the policy.
    client
        .request_ok(
            "endpoint.rtp.reinvite",
            json!({"endpoint_id": id, "sdp": foreign.make_sdp_offer()}),
        )
        .await;
    expected.send_pcmu(&[0xff; 160]).await;
    expect_receive_counts(&mut client, id, 1, 3).await;
    foreign.send_pcmu(&[0xff; 160]).await;
    expect_receive_counts(&mut client, id, 2, 3).await;

    // A physical peer transition restores NAT latching with the accepted SDP.
    client
        .request_ok(
            "endpoint.accept_answer",
            json!({"endpoint_id": id, "sdp": expected.make_sdp_answer(), "symmetric_rtp": true}),
        )
        .await;
    foreign.send_pcmu(&[0xff; 160]).await;
    expect_receive_counts(&mut client, id, 3, 3).await;
    let invalid = client
        .request(
            "endpoint.rtp.reinvite",
            json!({"endpoint_id": id, "sdp": "invalid", "symmetric_rtp": false}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], "ENDPOINT_ERROR");
    client
        .request_ok(
            "endpoint.update_direction",
            json!({"endpoint_id": id, "direction": "sendrecv"}),
        )
        .await;
    let mut third = TestRtpPeer::new().await;
    third.set_remote(address);
    third.send_pcmu(&[0xff; 160]).await;
    expect_receive_counts(&mut client, id, 4, 3).await;
    client.request_ok("session.destroy", json!({})).await;
}
