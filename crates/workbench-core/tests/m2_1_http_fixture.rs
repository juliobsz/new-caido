//! M2.1 acceptance fixture.
//!
//! `fixture_self_test_*` run by default and prove only the fixture (client,
//! origin, rebind check) using a fixture-owned stand-in relay. They are NOT
//! product acceptance.
//!
//! `m2_1_product_*` are `#[ignore]`d and target the real product listener
//! whose exact address is given in `M2_1_LISTENER` (e.g. `127.0.0.1:18080`).

#[path = "support/m2_1_http.rs"]
mod m2_1_http;

use std::net::SocketAddr;

use m2_1_http::*;

#[test]
fn fixture_self_test_direct_to_origin() {
    // Client -> origin with no listener at all: absolute-form is accepted by
    // the origin, so this checks framing, headers and bytes at both ends.
    let origin = Origin::start();
    let resp = send_via(origin.addr, origin.addr).expect("direct exchange");
    assert_response(&resp);
    let obs = origin.finish();
    assert_eq!(obs.request.body.len(), REQUEST_BODY.len());
}

#[test]
fn fixture_self_test_via_stand_in_then_rebind() {
    let origin = Origin::start();
    let relay = StandInRelay::start(origin.addr);
    let listener = relay.addr;
    let resp = send_via(listener, origin.addr).expect("exchange via stand-in");
    assert_response(&resp);
    origin.finish();
    relay.stop();
    let took = assert_rebinds(listener);
    assert!(took < REBIND_TIMEOUT);
}

#[test]
fn fixture_self_test_detects_missing_listener() {
    // A closed port must fail within IO_TIMEOUT, not hang.
    let addr = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let origin = Origin::start();
    assert!(send_via(addr, origin.addr).is_err());
}

#[test]
fn fixture_self_test_detects_altered_bytes() {
    let mut body = response_body();
    body[0x80] ^= 1;
    let resp = Message {
        start_line: format!("HTTP/1.1 {STATUS} {REASON}"),
        headers: vec![
            ("Content-Type".into(), RESPONSE_CONTENT_TYPE.into()),
            (RESPONSE_HEADER.0.into(), RESPONSE_HEADER.1.into()),
            ("Content-Length".into(), "256".into()),
        ],
        body,
    };
    assert!(std::panic::catch_unwind(|| assert_response(&resp)).is_err());
}

fn product_listener() -> SocketAddr {
    std::env::var("M2_1_LISTENER")
        .expect("set M2_1_LISTENER to the product listener address, e.g. 127.0.0.1:18080")
        .parse()
        .expect("M2_1_LISTENER must be ip:port")
}

/// Step 1 (product listening): one exchange through the product listener.
#[test]
#[ignore = "product acceptance: needs a running M2.1 listener at M2_1_LISTENER"]
fn m2_1_product_exchange() {
    let listener = product_listener();
    let origin = run_exchange(listener);
    println!("M2_1_ORIGIN={origin}");
    println!("expect stored: {METHOD} http://{origin}{PATH} -> {STATUS}");
}

/// Step 3 (after Stop): the exact listener address is free within 2 s.
#[test]
#[ignore = "product acceptance: run right after Stop with the same M2_1_LISTENER"]
fn m2_1_product_rebind_after_stop() {
    let took = assert_rebinds(product_listener());
    println!("rebound in {took:?}");
}
