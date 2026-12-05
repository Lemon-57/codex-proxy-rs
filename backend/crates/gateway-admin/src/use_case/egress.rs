//! 管理附加出口与设置的命令校验和快照发布

use gateway_core::{account::ProviderAccountId, runtime::SnapshotControl};
use sha2::{Digest as _, Sha256};

use crate::{
    model::{AdminError, MutationContext},
    ports::store::{
        AccountStore, EGRESS_MAX_POSITION, EgressAccountsPage, EgressAccountsQuery, EgressAddition,
        EgressCommit, EgressCommitInput, EgressReceipt, EgressRejection, EgressSettings,
        UpdateEgressSettings, parse_egress_member_url,
    },
};

use super::{map_store_error, publish_committed};

const RESOURCE: &str = "account egress";

fn invalid() -> AdminError {
    AdminError::invalid(EgressRejection::InvalidRequest.code())
}

fn validate_key(key: &str) -> Result<(), AdminError> {
    if !(8..=160).contains(&key.chars().count())
        || key.trim().is_empty()
        || key.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) async fn list(
    store: &dyn AccountStore,
    mut query: EgressAccountsQuery,
) -> Result<EgressAccountsPage, AdminError> {
    if query.after_id.as_deref() == Some("") {
        query.after_id = None;
    }
    if query.account_id.is_some()
        && (query.created_since.is_some() || query.after_id.is_some() || query.limit.is_some())
        || query.limit.is_some_and(|limit| !(1..=200).contains(&limit))
    {
        return Err(invalid());
    }
    for id in [&query.account_id, &query.after_id].into_iter().flatten() {
        ProviderAccountId::new(id).map_err(|_| invalid())?;
    }
    store
        .egress_accounts(query)
        .await
        .map_err(|error| map_store_error(error, RESOURCE))
}

pub(super) async fn commit(
    store: &dyn AccountStore,
    snapshot: &dyn SnapshotControl,
    input: EgressCommitInput,
    context: &MutationContext,
) -> Result<EgressReceipt, AdminError> {
    let account_id = ProviderAccountId::new(&input.account_id).map_err(|_| invalid())?;
    validate_key(&input.idempotency_key)?;
    let expected = &input.expected;
    if expected.outbound_proxy_id.trim().is_empty()
        || expected.outbound_proxy_id.len() > 128
        || expected.outbound_proxy_id.chars().any(char::is_control)
        || expected.primary_url_sha256.len() != 64
        || expected
            .primary_url_sha256
            .bytes()
            .any(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || !matches!(expected.plan_type.as_str(), "pro" | "prolite")
        || expected.members.len() > usize::from(EGRESS_MAX_POSITION)
        || !(1..=30).contains(&input.add.len())
        || input.add.iter().any(|member| member.position == 0)
    {
        return Err(invalid());
    }
    let add = input
        .add
        .iter()
        .map(|member| {
            let proxy = parse_egress_member_url(&member.proxy_url)
                .ok_or_else(|| AdminError::invalid(EgressRejection::UrlNotCanonical.code()))?;
            Ok(EgressAddition {
                position: member.position,
                proxy,
            })
        })
        .collect::<Result<Vec<_>, AdminError>>()?;
    // 固定字段顺序的序列化使 JSON 空白和对象键顺序不影响回执匹配
    let request = serde_json::to_vec(&input).map_err(|_| invalid())?;
    let receipt = store
        .commit_egress(
            EgressCommit {
                account_id,
                idempotency_key: input.idempotency_key,
                request_sha256: hex::encode(Sha256::digest(request)),
                expected: input.expected,
                add,
            },
            context,
        )
        .await
        .map_err(|error| map_store_error(error, RESOURCE))?;
    if !receipt.replayed {
        publish_committed(snapshot, receipt.config_revision).await?;
    }
    Ok(receipt)
}

pub(super) async fn receipt(
    store: &dyn AccountStore,
    key: &str,
) -> Result<EgressReceipt, AdminError> {
    validate_key(key)?;
    store
        .egress_receipt(key)
        .await
        .map_err(|error| map_store_error(error, RESOURCE))?
        .ok_or_else(|| AdminError::not_found(EgressRejection::CommitNotFound.code()))
}

pub(super) async fn settings(store: &dyn AccountStore) -> Result<EgressSettings, AdminError> {
    store
        .egress_settings()
        .await
        .map_err(|error| map_store_error(error, RESOURCE))
}

pub(super) async fn update_settings(
    store: &dyn AccountStore,
    snapshot: &dyn SnapshotControl,
    command: UpdateEgressSettings,
    context: &MutationContext,
) -> Result<EgressSettings, AdminError> {
    if command.expected_revision == 0
        || i64::try_from(command.expected_revision).is_err()
        || command.group_writes_enabled.is_none() && command.routing_enabled.is_none()
    {
        return Err(invalid());
    }
    let (settings, revision) = store
        .update_egress_settings(command, context)
        .await
        .map_err(|error| map_store_error(error, RESOURCE))?;
    publish_committed(snapshot, revision).await?;
    Ok(settings)
}
