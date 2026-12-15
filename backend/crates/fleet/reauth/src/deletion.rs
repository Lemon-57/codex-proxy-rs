//! 通过原生管理接口删除所选账号并核对实际移除结果
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::{PluginFault, client::HostClient};
use crate::{
    account_detail_optional, eligible,
    host::{admin, fault},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    account_ids: Vec<String>,
}

fn ids(payload: &[u8]) -> Result<Vec<String>, PluginFault> {
    let request: Request = serde_json::from_slice(payload).map_err(|_| fault("删除参数无效"))?;
    if request.account_ids.is_empty()
        || request.account_ids.len() > 100
        || request.account_ids.iter().collect::<BTreeSet<_>>().len() != request.account_ids.len()
        || request.account_ids.iter().any(|id| {
            id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        })
    {
        return Err(fault("每次删除需选择 1 至 100 个不同的账号"));
    }
    Ok(request.account_ids)
}

fn response_matches(result: &Value, ids: &[String]) -> bool {
    result["deletedCount"].as_u64() == Some(ids.len() as u64)
        && result["accountIds"].as_array().is_some_and(|values| {
            values.len() == ids.len()
                && values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<BTreeSet<_>>()
                    == ids.iter().map(String::as_str).collect::<BTreeSet<_>>()
        })
}

fn exact_eligible_account(account: &Value, id: &str) -> bool {
    account["id"] == id && eligible(account)
}

pub async fn remove(host: &HostClient, payload: &[u8]) -> Result<Vec<String>, PluginFault> {
    let ids = ids(payload)?;
    for id in &ids {
        let account = account_detail_optional(host, id)
            .await?
            .ok_or_else(|| fault("所选账号已不存在或不属于插件账号列表，请刷新后重试"))?;
        if !exact_eligible_account(&account, id) {
            return Err(fault("所选账号已不存在或不属于插件账号列表，请刷新后重试"));
        }
    }
    let result = admin(
        host,
        "POST",
        "/api/admin/accounts/delete",
        Some(json!({"provider":"openai","accountIds":ids})),
    )
    .await
    .map_err(|error| {
        fault(&format!(
            "删除结果未确认，请刷新账号列表核对；不会自动重复删除。{}",
            error.message
        ))
    })?;
    if !response_matches(&result, &ids) {
        return Err(fault(
            "RS 返回的删除账号或数量不匹配，请刷新核对；不会自动重复删除",
        ));
    }
    for id in &ids {
        match account_detail_optional(host, id).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(fault(
                    "删除已提交，但仍有账号未确认移除，请刷新核对；不会自动重复删除",
                ));
            }
            Err(error) => {
                return Err(fault(&format!(
                    "RS 已返回删除成功，但账号详情回读失败，请刷新核对；不会自动重复删除。{}",
                    error.message
                )));
            }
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
    fn selection_is_bounded_unique_and_has_no_confirmation_field() {
        assert_eq!(
            ids(br#"{"accountIds":["acct_one","acct_two"]}"#)
                .unwrap()
                .len(),
            2
        );
        for value in [
            json!({"accountIds":[]}),
            json!({"accountIds":["a","a"]}),
            json!({"accountIds":["../other"]}),
            json!({"accountIds":[""]}),
            json!({"accountIds":["a"],"confirmation":"anything"}),
            json!({"accountIds":(0..101).map(|i| format!("acct_{i}")).collect::<Vec<_>>()}),
        ] {
            assert!(ids(&serde_json::to_vec(&value).unwrap()).is_err());
        }
    }
    #[test]
    fn native_success_requires_exact_ids_and_count() {
        let ids = vec!["a".into(), "b".into()];
        assert!(response_matches(
            &json!({"deletedCount":2,"accountIds":["b","a"]}),
            &ids
        ));
        for value in [
            json!({"deletedCount":0,"accountIds":["a","b"]}),
            json!({"deletedCount":2,"accountIds":["a","a"]}),
            json!({"deletedCount":2,"accountIds":["a","other"]}),
            json!({"deletedCount":2,"accountIds":["a",null]}),
        ] {
            assert!(!response_matches(&value, &ids));
        }
    }
    #[test]
    fn detail_check_requires_the_exact_eligible_account() {
        let account = json!({
            "id":"acct_one",
            "provider":"openai",
            "authenticationKind":"oauth"
        });
        assert!(exact_eligible_account(&account, "acct_one"));
        assert!(!exact_eligible_account(&account, "acct_two"));
        assert!(!exact_eligible_account(
            &json!({"id":"acct_one","provider":"openai","authenticationKind":"api_key"}),
            "acct_one"
        ));
    }
}
