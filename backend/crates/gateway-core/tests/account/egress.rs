//! 验证出口组声明、主出口约束及成员凭据脱敏

use std::sync::Arc;

use gateway_core::account::{EgressGroup, EgressMember, OutboundProxy};

#[test]
fn declared_egress_requires_a_primary_even_with_routing_disabled() {
    let account = super::account("acct_egress");
    assert_eq!(account.egress(), &EgressGroup::default());
    assert!(!account.egress_blocked());

    let primary = OutboundProxy::parse("http://127.0.0.1:20001/").unwrap();
    let member = EgressMember::new(1, OutboundProxy::parse("http://127.0.0.1:30001/").unwrap());
    for members in [Arc::from([]), Arc::from([member])] {
        let account = account.clone().with_egress(EgressGroup {
            declared: true,
            members,
        });
        assert!(account.egress_blocked());
        assert!(account.outbound_proxy().is_none());

        let account = account.with_outbound_proxy(Some(primary.clone()));
        assert!(!account.egress_blocked());
        assert_eq!(account.outbound_proxy(), Some(&primary));
        assert!(account.with_outbound_proxy(None).egress_blocked());
    }
}

#[test]
fn with_egress_declares_members_and_normalizes_their_order() {
    let account = super::account("acct_unsorted_egress");
    assert_eq!(account.clone().with_egress(EgressGroup::default()), account);

    let first = EgressMember::new(1, OutboundProxy::parse("http://127.0.0.1:30001/").unwrap());
    let second = EgressMember::new(2, OutboundProxy::parse("http://127.0.0.1:30002/").unwrap());
    let sorted = account.clone().with_egress(EgressGroup {
        declared: true,
        members: Arc::from([first.clone(), second.clone()]),
    });
    let projected = account.with_egress(EgressGroup {
        declared: false,
        members: Arc::from([second, first]),
    });
    assert_eq!(projected, sorted);
    assert!(projected.egress_blocked());
}

#[test]
fn member_uses_its_dial_endpoint_and_redacts_the_proxy_url() {
    let url = "http://fixture-user:fixture-password@127.0.0.1:30002/";
    let proxy = OutboundProxy::parse(url)
        .unwrap()
        .with_max_websocket_connections(3);
    let endpoint = proxy.dial_endpoint();
    let member = EgressMember::new(2, proxy);
    assert_eq!(member.position(), 2);
    assert_eq!(member.proxy().max_websocket_connections(), 0);
    assert_eq!(member.endpoint(), &endpoint);
    assert_eq!(member.proxy().expose_url(), url);

    let debug = format!("{member:?}");
    for value in ["fixture-user", "fixture-password", "127.0.0.1:30002"] {
        assert!(!debug.contains(value));
    }
}
