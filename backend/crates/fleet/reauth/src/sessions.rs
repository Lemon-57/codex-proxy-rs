//! 在已验证的新授权上退出其他设备，随后由 RS 原生刷新 RT 并复核设备目录
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::{PluginFault, client::HostClient};
use crate::{detail, host::fault, native, recovery, require_idle, settings, verification};
use serde_json::{Value, json};

pub async fn prepare(
    host: &HostClient,
    id: &str,
    device: &Value,
    snapshot: &Value,
) -> Result<(Value, Value), PluginFault> {
    let device = device
        .as_str()
        .filter(|v| uuid::Uuid::parse_str(v).is_ok())
        .ok_or_else(|| fault("本次设备标识未确认，未登出其他设备"))?;
    let expected = snapshot["postAuthorizationSettings"].clone();
    let revision = snapshot["authorizedCredentialRevision"]
        .as_u64()
        .ok_or_else(|| fault("原生保存的精确凭据版本缺失，未登出其他设备"))?;
    let current = detail(host, id).await?;
    require_idle(&current)?;
    if current["enabled"] != false
        || settings(&current) != expected
        || current["_credentialRevision"].as_u64() != Some(revision)
    {
        return Err(fault("新授权写回后账号配置发生变化，未登出其他设备"));
    }
    let credential = recovery::credential(host, id).await?;
    if credential.credential_revision != revision {
        return Err(fault("新授权凭据版本变化，未登出其他设备"));
    }
    let subject = recovery::subject(&credential)?;
    let tokens = recovery::tokens(&credential);
    let check = json!({"event":"same_workspace","workspaceId":current["accountId"],"originalWorkspaceId":current["accountId"],"tokens":tokens});
    let (identity, _) = recovery::validate(&check, &expected)?;
    if Some(subject.as_str()) != identity["sub"].as_str()
        || credential.facts.upstream_user_id.as_deref() != current["userId"].as_str()
        || credential.facts.upstream_account_id.as_deref() != current["accountId"].as_str()
        || credential.facts.email.as_deref() != current["email"].as_str()
    {
        return Err(fault("新授权身份或凭据版本不一致，未登出其他设备"));
    }
    let endpoint = crate::proxy(host, &current).await?;
    let input = json!({"action":"cleanup_sessions","tokens":{"access_token":tokens["access_token"],"id_token":tokens["id_token"]},"email":current["email"],"userId":current["userId"],"accountId":current["accountId"],"planType":current["planType"],"deviceId":device,"proxy":endpoint});
    let mut next = snapshot.clone();
    crate::json::set(&mut next, "phase", json!("cleanup"));
    crate::json::set(&mut next, "deviceId", json!(device));
    Ok((input, next))
}

pub async fn verify(
    host: &HostClient,
    id: &str,
    snapshot: &Value,
    result: &Value,
) -> Result<(Value, Value), PluginFault> {
    if result["event"] != "sessions_cleaned"
        || result["otherSessionsRevoked"] != true
        || result["revokedCount"].as_u64().is_none_or(|n| n > 1000)
        || result["retainedSessionId"].as_str().is_none_or(|value| {
            value.is_empty() || value.len() > 512 || value.chars().any(char::is_whitespace)
        })
    {
        return Err(fault(
            "其他设备退出或本次 RT 刷新未确认，账号保持暂停，请人工核对",
        ));
    }
    let expected = snapshot["postAuthorizationSettings"].clone();
    let revision = snapshot["authorizedCredentialRevision"]
        .as_u64()
        .ok_or_else(|| fault("原生保存的精确凭据版本缺失，账号保持暂停"))?;
    let refreshed = verification::refresh(host, id, &expected, revision).await?;
    let current = detail(host, id).await?;
    let tokens = recovery::tokens(&refreshed.credential);
    let input = json!({"action":"verify_sessions","tokens":{"access_token":tokens["access_token"],"id_token":tokens["id_token"]},"email":current["email"],"userId":current["userId"],"accountId":current["accountId"],"planType":current["planType"],"deviceId":snapshot["deviceId"],"proxy":crate::proxy(host,&current).await?,"expectedSessionId":result["retainedSessionId"]});
    let mut next = snapshot.clone();
    crate::json::set(&mut next, "phase", json!("verify"));
    crate::json::set(
        &mut next,
        "credentialRevision",
        json!(refreshed.credential.credential_revision),
    );
    Ok((input, next))
}

pub async fn finish(
    host: &HostClient,
    id: &str,
    snapshot: &Value,
    result: &Value,
) -> Result<(), PluginFault> {
    if result["event"] != "sessions_verified"
        || result["otherSessionsRevoked"] != true
        || result["currentSessionRetained"] != true
    {
        return Err(fault("RS 原生刷新后的设备目录未确认，账号保持暂停"));
    }
    let expected = snapshot["postAuthorizationSettings"].clone();
    let revision = snapshot["credentialRevision"]
        .as_u64()
        .ok_or_else(|| fault("最终核验版本缺失，账号保持暂停"))?;
    native::restore(
        host,
        id,
        &expected,
        revision,
        snapshot["resumeEnabled"] == true,
    )
    .await
}
