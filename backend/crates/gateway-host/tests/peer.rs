//! 验证互联刷新在构建 HTTP client 前阻断失去主出口的账号

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use gateway_admin::ports::peer::{PeerConnection, PeerTransport};
use gateway_core::{
    account::{
        CredentialRevision, EgressGroup, EgressMember, OutboundProxy, ProviderAccount,
        ProviderAccountId, UpstreamInfoFailure,
    },
    routing::ProviderKind,
};
use gateway_host::peer::HttpPeerTransport;

#[tokio::test]
async fn peer_rejects_api_key_with_a_group_and_no_primary_before_building_a_client() {
    let built = Arc::new(AtomicUsize::new(0));
    let builds = Arc::clone(&built);
    let transport = HttpPeerTransport::with_client_builder(move |_| {
        builds.fetch_add(1, Ordering::Relaxed);
        Err::<reqwest::Client, ()>(())
    });
    let account = ProviderAccount::new(
        ProviderAccountId::new("acct_peer_fixture").unwrap(),
        ProviderKind::new("openai").unwrap(),
        "Peer fixture".to_owned(),
        None,
        "api_key".to_owned(),
        CredentialRevision::new(1).unwrap(),
        None,
    );
    let blocked = account.clone().with_egress(EgressGroup {
        declared: true,
        members: Arc::from([EgressMember::new(
            1,
            OutboundProxy::parse("http://127.0.0.1:9").unwrap(),
        )]),
    });
    let connection = PeerConnection {
        base_url: "http://127.0.0.1:9".to_owned(),
        bearer_token: "fixture-token".into(),
    };
    let failure = transport.fetch(&blocked, &connection).await.unwrap_err();
    assert!(matches!(failure.kind, UpstreamInfoFailure::Unavailable));
    assert!(failure.retry_after.is_none());
    assert_eq!(built.load(Ordering::Relaxed), 0);

    assert!(transport.fetch(&account, &connection).await.is_err());
    assert_eq!(built.load(Ordering::Relaxed), 1);
}
