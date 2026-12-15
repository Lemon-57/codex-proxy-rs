//! 通过 RS 原生接口核验已保存的 RT 与轮换结果，确认后恢复调度
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::{PluginFault, call::host::AuthCredential, client::HostClient};
use crate::{
    detail,
    host::{NATIVE_REFRESH_PATH, admin, fault, is_refresh_lease_busy},
    native, recovery, require_idle, settings,
};
use serde_json::{Value, json};
use std::time::Duration;

const LEASE_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

fn require_paused_revision(
    account: &Value,
    expected: &Value,
    revision: u64,
) -> Result<(), PluginFault> {
    require_idle(account)?;
    if settings(account) != *expected
        || account["enabled"] != false
        || account["_credentialRevision"].as_u64() != Some(revision)
    {
        return Err(fault("原生 RT 验证前配置或凭据版本变化，请核对账号状态"));
    }
    Ok(())
}

pub(crate) struct Refreshed {
    pub credential: AuthCredential,
}

pub(crate) async fn refresh(
    host: &HostClient,
    id: &str,
    expected: &Value,
    revision: u64,
) -> Result<Refreshed, PluginFault> {
    let current = detail(host, id).await?;
    require_paused_revision(&current, expected, revision)?;
    let before = recovery::credential(host, id).await?;
    if before.credential_revision != revision {
        return Err(fault("原生 RT 验证前凭据版本变化，账号保持暂停"));
    }
    let check = json!({"event":"same_workspace","workspaceId":current["accountId"],"originalWorkspaceId":current["accountId"],"tokens":recovery::tokens(&before)});
    let (identity, _) = recovery::validate(&check, expected)?;
    let mut delays = LEASE_RETRY_DELAYS.into_iter();
    loop {
        match admin(
            host,
            "POST",
            NATIVE_REFRESH_PATH,
            Some(json!({"accountId":id})),
        )
        .await
        {
            Ok(_) => break,
            Err(error) if is_refresh_lease_busy(&error) => {
                let delay = delays.next().ok_or_else(|| {
                    fault("RS 原生 RT 刷新持续繁忙，未向上游发出刷新请求，账号保持暂停")
                })?;
                tokio::time::sleep(delay).await;
                let retry = detail(host, id).await?;
                require_paused_revision(&retry, expected, revision)?;
                if retry["outboundProxyId"] != current["outboundProxyId"] {
                    return Err(fault("原生 RT 重试前固定代理已变化，请核对账号状态"));
                }
            }
            Err(error) => {
                return Err(fault(&format!(
                    "RS 原生 RT 刷新未确认：{}，账号保持暂停，不自动重放",
                    error.message
                )));
            }
        }
    }
    let after = detail(host, id).await?;
    require_idle(&after)?;
    let saved = recovery::credential(host, id).await?;
    if settings(&after) != *expected
        || after["_credentialRevision"].as_u64() != Some(revision + 1)
        || saved.credential_revision != revision + 1
    {
        return Err(fault("原生 RT 刷新保存或精确版本未确认，账号保持暂停"));
    }
    let check = json!({"event":"same_workspace","workspaceId":after["accountId"],"originalWorkspaceId":after["accountId"],"tokens":recovery::tokens(&saved)});
    let renewed = recovery::validate(&check, expected)?;
    if renewed.0["sub"] != identity["sub"] {
        return Err(fault("原生 RT 刷新后的主体变化，账号保持暂停"));
    }
    Ok(Refreshed { credential: saved })
}

pub async fn finish(host: &HostClient, id: &str, snapshot: &Value) -> Result<(), PluginFault> {
    let expected = &snapshot["postAuthorizationSettings"];
    let revision = snapshot["authorizedCredentialRevision"]
        .as_u64()
        .ok_or_else(|| fault("原生保存的精确凭据版本缺失，账号保持暂停"))?;
    let refreshed = refresh(host, id, expected, revision).await?;
    native::restore(
        host,
        id,
        expected,
        refreshed.credential.credential_revision,
        snapshot["resumeEnabled"] == true,
    )
    .await
}
