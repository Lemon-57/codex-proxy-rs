//! 经管理员显式确认后批量启用已验证固定代理和原生 RT 的停用账号，禁止启用异常、直连或旧格式 RT 账号
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]

use crate::sdk::{PluginFault, client::HostClient};
use crate::{
    Queue, detail,
    host::{admin, fault},
    recovery, require_idle,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const CONFIRMATION: &str = "enable_verified_accounts";
const MAX_ENABLE_BATCH: usize = 100;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    account_ids: Vec<String>,
    confirmation: String,
}

fn parse_ids(payload: &[u8]) -> Result<Vec<String>, PluginFault> {
    let request: Request = serde_json::from_slice(payload).map_err(|_| fault("启用参数无效"))?;
    if request.confirmation != CONFIRMATION {
        return Err(fault("必须由管理员明确确认后再启用所选账号"));
    }
    if request.account_ids.is_empty()
        || request.account_ids.len() > MAX_ENABLE_BATCH
        || request.account_ids.iter().collect::<BTreeSet<_>>().len() != request.account_ids.len()
        || request.account_ids.iter().any(|id| {
            id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        })
    {
        return Err(fault("每次启用需选择 1 至 100 个不同的账号"));
    }
    Ok(request.account_ids)
}

fn refresh_token_is_native(material: &Value) -> bool {
    let Some(token) = material.get("refresh_token").and_then(Value::as_str) else {
        return false;
    };
    let trimmed = token.trim();
    !trimmed.is_empty()
        && !trimmed.to_ascii_lowercase().starts_with("xyhelpertoken")
        && !trimmed
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

fn account_eligible_for_enable(account: &Value) -> Result<(u64, String), PluginFault> {
    if account["enabled"] != false {
        return Err(fault("所选账号包含已启用记录，请刷新后只选择已停用账号"));
    }
    if account["status"] == "error" || account["_credentialState"] != "ready" {
        return Err(fault("所选账号包含异常或凭据未就绪记录，未启用任何账号"));
    }
    if account["hasRefreshToken"] != true {
        return Err(fault("所选账号缺少有效 RT，未启用任何账号"));
    }
    let proxy = account["outboundProxyEndpoint"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| fault("所选账号未绑定固定代理，禁止直连启用，未启用任何账号"))?
        .to_owned();
    let revision = account["_credentialRevision"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| fault("所选账号凭据版本未确认，未启用任何账号"))?;
    require_idle(account)?;
    Ok((revision, proxy))
}

pub async fn enable(
    host: &HostClient,
    queue: &Queue,
    payload: &[u8],
) -> Result<Vec<String>, PluginFault> {
    let ids = parse_ids(payload)?;
    let mut expected = BTreeMap::<String, (u64, String)>::new();
    for id in &ids {
        if queue.account_active(id) {
            return Err(fault("所选账号仍有排队或执行中的授权任务，未启用任何账号"));
        }
        let account = detail(host, id).await?;
        let (revision, proxy) = account_eligible_for_enable(&account)?;
        let credential = recovery::credential(host, id).await?;
        if credential.credential_revision != revision {
            return Err(fault(
                "所选账号凭据版本已变化，请刷新后重试，未启用任何账号",
            ));
        }
        if !refresh_token_is_native(&recovery::tokens(&credential)) {
            return Err(fault(
                "所选账号包含旧格式 xyhelpertoken 或无效 RT，须先完成原生重新授权；未启用任何账号",
            ));
        }
        expected.insert(id.clone(), (revision, proxy));
    }

    admin(
        host,
        "POST",
        "/api/admin/accounts/batch-update",
        Some(json!({"accountIds": ids, "enabled": true})),
    )
    .await
    .map_err(|error| {
        fault(&format!(
            "启用结果未确认，请刷新账号列表核对；不会自动重试。{}",
            error.message
        ))
    })?;

    for id in &ids {
        let after = detail(host, id).await.map_err(|error| {
            fault(&format!(
                "RS 已返回启用成功，但账号详情回读失败，请刷新核对。{}",
                error.message
            ))
        })?;
        let Some((_, expected_proxy)) = expected.get(id) else {
            return Err(fault("启用回读身份异常，请刷新核对"));
        };
        if after["enabled"] != true
            || after["outboundProxyEndpoint"].as_str() != Some(expected_proxy.as_str())
        {
            return Err(fault(
                "启用后回读发现启停状态或固定代理不一致，请立即在账号管理核对",
            ));
        }
    }
    Ok(ids)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;

    #[test]
    fn enable_request_requires_explicit_confirmation_and_bounded_unique_ids() {
        assert_eq!(
            parse_ids(
                br#"{"accountIds":["acct_1","acct_2"],"confirmation":"enable_verified_accounts"}"#
            )
            .unwrap()
            .len(),
            2
        );
        for payload in [
            json!({"accountIds":["acct_1"],"confirmation":"wrong"}),
            json!({"accountIds":[],"confirmation":"enable_verified_accounts"}),
            json!({"accountIds":["acct_1","acct_1"],"confirmation":"enable_verified_accounts"}),
            json!({"accountIds":["../bad"],"confirmation":"enable_verified_accounts"}),
            json!({"accountIds":(0..101).map(|i| format!("acct_{i}")).collect::<Vec<_>>(),"confirmation":"enable_verified_accounts"}),
        ] {
            assert!(parse_ids(&serde_json::to_vec(&payload).unwrap()).is_err());
        }
    }

    #[test]
    fn legacy_xyhelper_tokens_are_rejected_and_native_rt_passes() {
        assert!(refresh_token_is_native(
            &json!({"refresh_token": "rt.native.example"})
        ));
        assert!(!refresh_token_is_native(
            &json!({"refresh_token": "xyhelpertoken_abc"})
        ));
        assert!(!refresh_token_is_native(
            &json!({"refresh_token": "XYHelperToken123"})
        ));
        assert!(!refresh_token_is_native(&json!({"refresh_token": ""})));
        assert!(!refresh_token_is_native(&json!({})));
    }

    #[test]
    fn account_preconditions_require_paused_ready_proxy_and_idle() {
        let valid = json!({
            "enabled": false,
            "status": "disabled",
            "_credentialState": "ready",
            "_credentialRevision": 3,
            "hasRefreshToken": true,
            "outboundProxyEndpoint": "http://127.0.0.1:25539/",
            "capacity": {"usedSlots": 0}
        });
        assert_eq!(
            account_eligible_for_enable(&valid).unwrap(),
            (3, "http://127.0.0.1:25539/".to_owned())
        );
        for (key, value) in [
            ("enabled", json!(true)),
            ("status", json!("error")),
            ("_credentialState", json!("invalid")),
            ("hasRefreshToken", json!(false)),
            ("outboundProxyEndpoint", json!("")),
            ("capacity", json!({"usedSlots": 1})),
        ] {
            let mut bad = valid.clone();
            bad[key] = value;
            assert!(account_eligible_for_enable(&bad).is_err(), "{key}");
        }
    }
}
