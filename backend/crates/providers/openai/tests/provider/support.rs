//! Provider 出口行为回归使用的回环代理和内存账号夹具

use std::{collections::BTreeSet, net::SocketAddr, sync::Arc, time::Duration};

use gateway_core::{
    account::{
        AccountConcurrency, EgressGroup, EgressMember, NewProviderAccount, OutboundProxy,
        ProviderAccount, ProviderAccountId, ProviderAccountStore,
    },
    engine::AttemptContext,
    error::ProviderError,
    provider_ports::ProviderConcurrencyPool,
    routing::{
        ClientRoutingScope, FrozenAccountScope, ProviderKind, RuntimeAccount,
        RuntimeAccountDirectory,
    },
};
use provider_openai::credential::egress::{EgressAssignment, EgressHints, EgressPlanner};
use tokio::{net::TcpListener, time::timeout};

use crate::support::MemoryAccountStore;

pub(crate) const WAIT: Duration = Duration::from_secs(5);

pub(crate) fn proxy_at(address: SocketAddr) -> OutboundProxy {
    OutboundProxy::parse(&format!("http://{address}")).unwrap()
}

pub(crate) fn egress_account_scope(accounts: &[&str]) -> Arc<FrozenAccountScope> {
    let provider = ProviderKind::new("openai").unwrap();
    let directory = accounts
        .iter()
        .map(|id| {
            (
                ProviderAccountId::new(*id).unwrap(),
                RuntimeAccount::new(provider.clone(), BTreeSet::new()),
            )
        })
        .collect();
    Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(directory)),
        ClientRoutingScope::all_accounts(),
    ))
}

pub(crate) async fn set_egress_members(
    store: &MemoryAccountStore,
    id: &str,
    members: impl Into<Arc<[EgressMember]>>,
) -> ProviderAccount {
    let id = ProviderAccountId::new(id).unwrap();
    let loaded = store.load_current_credential(&id).await.unwrap();
    let account = loaded.account.with_egress(EgressGroup {
        declared: true,
        members: members.into(),
    });
    // 内存 store 没有成员写入端口，顺序测试用同一凭据重建投影
    store.delete_account(&id).await.unwrap();
    store
        .create_account(NewProviderAccount {
            account: account.clone(),
            credential: loaded.credential,
            model_access: None,
        })
        .await
        .unwrap();
    account
}

pub(crate) async fn assert_no_dial(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "unexpected TCP connection to {}",
        listener.local_addr().unwrap(),
    );
}

pub(crate) fn reserve_egress(
    account: &ProviderAccount,
    attempt: &AttemptContext,
) -> Result<EgressAssignment, Box<ProviderError>> {
    EgressPlanner::shared().select(
        account,
        (
            ProviderConcurrencyPool::Shared,
            AccountConcurrency::Unlimited,
        ),
        &EgressHints {
            request_id: attempt.request_id(),
            sticky_key: None,
            response_id: None,
            exact_websocket_continuation: false,
        },
        attempt,
        None,
    )
}
