//! 验证阻断哨兵在 HTTP 和独立拨号路径上均被拒绝

use gateway_core::account::{InvalidOutboundProxy, OutboundProxy};
use gateway_egress::{for_destination, http_client};
use url::Url;

#[test]
fn http_client_rejects_the_blocked_proxy_before_building_a_client() {
    let blocked = OutboundProxy::blocked();
    let same_url = OutboundProxy::parse(blocked.expose_url()).unwrap();

    assert_eq!(blocked.expose_url(), "http://egress-blocked.invalid:9/");
    assert!(blocked.is_blocked());
    assert!(!same_url.is_blocked());
    assert!(http_client(Some(&same_url)).is_ok());
    assert!(matches!(
        http_client(Some(&blocked)),
        Err(InvalidOutboundProxy)
    ));
}

#[test]
fn destination_resolution_rejects_blocked_proxy_for_all_target_schemes() {
    let blocked = OutboundProxy::blocked();
    let same_url = OutboundProxy::parse(blocked.expose_url()).unwrap();
    for target in ["http", "https", "ws", "wss", "ftp"] {
        let destination = Url::parse(&format!("{target}://destination.invalid/")).unwrap();

        assert_eq!(
            for_destination(Some(&blocked), &destination),
            Err(InvalidOutboundProxy)
        );
        assert_eq!(
            for_destination(Some(&same_url), &destination),
            Ok(Some(&same_url))
        );
    }
}
