#![warn(clippy::indexing_slicing)]

use std::vec;

use rstest::rstest;

use mirrord_layer_tests::*;
use mirrord_protocol::{
    ClientMessage, DaemonMessage, DnsLookupError,
    ResolveErrorKindInternal::NoRecordsFound,
    dns::{DnsLookup, GetAddrInfoRequestV2, GetAddrInfoResponse, LookupRecord},
};

#[rstest]
#[tokio::test]
async fn test_dns_resolve(#[values(Application::RustDnsResolve)] application: Application) {
    let (mut test_process, mut intproxy) = application
        .start_process(Layer::Preload, vec![("MIRRORD_REMOTE_DNS", "true")], None)
        .await;

    let msg = intproxy.recv().await;
    let ClientMessage::GetAddrInfoRequestV2(GetAddrInfoRequestV2 { node, .. }) = msg else {
        panic!("Invalid message received from layer: {msg:?}");
    };

    intproxy
        .send(DaemonMessage::GetAddrInfoResponse(GetAddrInfoResponse(Ok(
            DnsLookup(vec![LookupRecord {
                name: node,
                ip: "93.184.216.34".parse::<std::net::IpAddr>().unwrap(),
            }]),
        ))))
        .await;

    let msg = intproxy.recv().await;
    let ClientMessage::GetAddrInfoRequestV2(GetAddrInfoRequestV2 { .. }) = msg else {
        panic!("Invalid message received from layer: {msg:?}");
    };

    intproxy
        .send(DaemonMessage::GetAddrInfoResponse(GetAddrInfoResponse(
            Err(mirrord_protocol::ResponseError::DnsLookup(DnsLookupError {
                kind: NoRecordsFound(3),
            })),
        )))
        .await;

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}
