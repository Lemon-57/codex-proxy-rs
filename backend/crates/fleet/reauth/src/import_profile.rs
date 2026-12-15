//! 导入账号的起止时间、默认身份展示及共享权重策略
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::{PluginFault, client::HostClient};
use crate::{detail, host::fault, onboarding, recovery, require_idle, settings};
use serde_json::{Value, json};

pub fn supported(expected: &Value) -> bool {
    expected["planType"].as_str().is_some_and(|plan| {
        matches!(
            plan.trim().to_ascii_lowercase().as_str(),
            "pro" | "prolite" | "self_serve_business_prolite"
        )
    })
}

pub fn default_profile(expected: &Value) -> Option<(&'static str, Option<u64>, Option<u64>)> {
    let plan = expected["planType"].as_str()?.trim();
    if plan.eq_ignore_ascii_case("plus") {
        return Some(("GPT Pro", Some(5), Some(1)));
    }
    if !plan.eq_ignore_ascii_case("free") {
        return None;
    }
    let email = expected["email"].as_str()?.trim().to_ascii_lowercase();
    let domain = email.rsplit_once('@')?.1;
    if domain == "gmx.com" {
        Some(("GPT Free", None, None))
    } else if domain == "outlook.com" {
        Some(("ChatGPT Image", Some(3), Some(1)))
    } else {
        None
    }
}

pub async fn apply(
    host: &HostClient,
    transport: &Value,
    id: &str,
    expected: &Value,
    revision: u64,
    started_at: u64,
) -> Result<Value, PluginFault> {
    let before = detail(host, id).await?;
    require_idle(&before)?;
    if settings(&before) != *expected
        || before["enabled"] != false
        || before["_credentialRevision"].as_u64() != Some(revision)
    {
        return Err(fault("Pro/ProLite 导入配置或凭据变化，账号保持暂停"));
    }
    let credential = recovery::credential(host, id).await?;
    if credential.credential_revision != revision {
        return Err(fault("Pro/ProLite 导入凭据版本未确认，账号保持暂停"));
    }
    if supported(expected) {
        recovery::validate(
            &json!({"event":"same_workspace","workspaceId":before["accountId"],"originalWorkspaceId":before["accountId"],"tokens":recovery::tokens(&credential)}),
            expected,
        )?;
    }
    let proof = onboarding::request(
        host,
        transport,
        "/_management/onboarding/ipv6-check",
        json!({"accountId":id,"credentialRevision":revision}),
    )
    .await
    .map_err(|_| fault("导入账号独立固定 IPv6 未验证，请核对本次预留；不使用共享出口"))?;
    if proof["accountId"] != id
        || proof["credentialRevision"].as_u64() != Some(revision)
        || proof["independentIPv6"] != true
    {
        return Err(fault("导入账号独立 IPv6 回执不一致，请核对本次预留"));
    }
    let schedule = supported(expected)
        .then(|| scheduling(expected, &proof))
        .transpose()?;
    let expected = &apply_details(host, transport, id, expected, revision, started_at).await?;
    let Some((concurrency, weight)) = schedule else {
        if let Some((default_group, default_concurrency, default_weight)) =
            default_profile(expected)
        {
            let has_explicit_groups = expected["groups"]
                .as_array()
                .is_some_and(|groups| !groups.is_empty());
            if !has_explicit_groups && !crate::grouping::in_mother_group(expected) {
                let group = crate::grouping::destination(host, default_group).await?;
                let guard = detail(host, id).await?;
                require_idle(&guard)?;
                if settings(&guard) != *expected
                    || guard["_credentialRevision"].as_u64() != Some(revision)
                {
                    return Err(fault("默认分组写入前配置或凭据变化，账号保持暂停"));
                }
                let mut update = json!({"accountIds":[id],"groupIds":[group]});
                if let Some(c) = default_concurrency {
                    crate::json::set(&mut update, "concurrencyLimit", json!(c));
                }
                if let Some(w) = default_weight {
                    crate::json::set(&mut update, "weight", json!(w));
                }
                onboarding::request(host, transport, "/api/admin/accounts/batch-update", update)
                    .await?;
                let after = detail(host, id).await?;
                let saved = recovery::credential(host, id).await?;
                let mut wanted = expected.clone();
                if let Some(c) = default_concurrency {
                    crate::json::set(&mut wanted, "concurrencyLimit", json!(c));
                }
                if let Some(w) = default_weight {
                    crate::json::set(&mut wanted, "weight", json!(w));
                }
                let groups = after["groups"].as_array();
                if !groups.is_some_and(|groups| {
                    groups.len() == 1
                        && groups.first().is_some_and(|item| {
                            item["id"] == group
                                && item["name"] == default_group
                                && item["enabled"] == true
                        })
                }) {
                    return Err(fault("默认分组读回未确认，账号保持暂停"));
                }
                crate::json::set(&mut wanted, "groups", after["groups"].clone());
                if settings(&after) != wanted
                    || after["_credentialRevision"].as_u64() != Some(revision)
                    || saved.credential_revision != revision
                    || saved.facts.material != credential.facts.material
                {
                    return Err(fault("默认分组或凭据读回未确认，账号保持暂停"));
                }
                return Ok(wanted);
            }
        }
        return Ok(expected.clone());
    };
    // 母号在 ChatGPT Team 分组，由 Team 空间维护，重新授权后不改分组。
    let group = if crate::grouping::in_mother_group(expected) {
        None
    } else {
        Some(crate::grouping::destination(host, "GPT Pro").await?)
    };
    let guard = detail(host, id).await?;
    require_idle(&guard)?;
    if settings(&guard) != *expected || guard["_credentialRevision"].as_u64() != Some(revision) {
        return Err(fault("Pro/ProLite 策略写入前配置或凭据变化，账号保持暂停"));
    }
    let mut update = json!({"accountIds":[id],"concurrencyLimit":concurrency,"weight":weight});
    if let Some(group) = &group {
        crate::json::set(&mut update, "groupIds", json!([group]));
    }
    onboarding::request(host, transport, "/api/admin/accounts/batch-update", update).await?;
    let after = detail(host, id).await?;
    let saved = recovery::credential(host, id).await?;
    let mut wanted = expected.clone();
    crate::json::set(&mut wanted, "concurrencyLimit", json!(concurrency));
    crate::json::set(&mut wanted, "weight", json!(weight));
    if let Some(group) = &group {
        let groups = after["groups"].as_array();
        if !groups.is_some_and(|groups| {
            groups.len() == 1
                && groups.first().is_some_and(|item| {
                    item["id"].as_str() == Some(group.as_str())
                        && item["name"] == "GPT Pro"
                        && item["enabled"] == true
                })
        }) {
            return Err(fault("Pro/ProLite 分组读回未确认，账号保持暂停"));
        }
        crate::json::set(&mut wanted, "groups", after["groups"].clone());
    }
    if settings(&after) != wanted
        || after["_credentialRevision"].as_u64() != Some(revision)
        || saved.credential_revision != revision
        || saved.facts.material != credential.facts.material
    {
        return Err(fault(
            "Pro/ProLite 并发、权重、分组或凭据读回未确认，账号保持暂停",
        ));
    }
    Ok(wanted)
}

fn import_dates(started_at: u64) -> Result<(String, String), PluginFault> {
    let start = i64::try_from(started_at)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .ok_or_else(|| fault("导入开始时间缺失，账号保持暂停"))?;
    let end = start
        .checked_add_signed(chrono::Duration::days(30))
        .ok_or_else(|| fault("导入到期时间超出范围，账号保持暂停"))?;
    Ok((start.to_rfc3339(), end.to_rfc3339()))
}

pub(crate) async fn apply_details(
    host: &HostClient,
    transport: &Value,
    id: &str,
    expected: &Value,
    revision: u64,
    started_at: u64,
) -> Result<Value, PluginFault> {
    apply_details_with_schedule(host, transport, id, expected, revision, started_at, None).await
}

/// 新建网关账号导入要求保留调用方指定的并发与权重，不能再套用 Team/Plus 的固定导入调度。
pub(crate) async fn apply_details_with_schedule(
    host: &HostClient,
    transport: &Value,
    id: &str,
    expected: &Value,
    revision: u64,
    started_at: u64,
    requested_schedule: Option<(u64, u64)>,
) -> Result<Value, PluginFault> {
    let (start, end) = import_dates(started_at)?;
    let mut wanted = expected.clone();
    crate::json::set(&mut wanted, "name", expected["email"].clone());
    crate::json::set(&mut wanted, "manualStartsAt", json!(start));
    crate::json::set(&mut wanted, "manualExpiresAt", json!(end));
    let plan = expected["planType"].as_str().unwrap_or_default().trim();
    if let Some((concurrency, weight)) = requested_schedule {
        crate::json::set(&mut wanted, "concurrencyLimit", json!(concurrency));
        crate::json::set(&mut wanted, "weight", json!(weight));
    } else if let Some((concurrency, weight)) = crate::plans::import_schedule(plan) {
        crate::json::set(&mut wanted, "concurrencyLimit", json!(concurrency));
        crate::json::set(&mut wanted, "weight", json!(weight));
    }
    if plan.eq_ignore_ascii_case(crate::plans::BUSINESS_PROLITE) {
        crate::json::set(&mut wanted, "supplier", json!("shannian"));
        crate::json::set(&mut wanted, "concurrencyLimit", json!(10));
        crate::json::set(&mut wanted, "weight", json!(20));
    } else if crate::plans::team(plan)
        && expected["supplier"]
            .as_str()
            .is_none_or(|v| v.trim().is_empty())
    {
        crate::json::set(&mut wanted, "supplier", json!("AI_change_future"));
    }
    let guard = detail(host, id).await?;
    require_idle(&guard)?;
    if settings(&guard) != *expected || guard["_credentialRevision"].as_u64() != Some(revision) {
        return Err(fault("导入信息写入前账号配置或凭据变化，账号保持暂停"));
    }
    let group_ids: Vec<_> = expected["groups"]
        .as_array()
        .ok_or_else(|| fault("导入分组信息缺失，账号保持暂停"))?
        .iter()
        .map(|g| g["id"].clone())
        .collect();
    let update = json!({
        "accountId":id,"name":wanted["name"],"notes":expected["notes"],"enabled":false,
        "concurrencyLimit":wanted["concurrencyLimit"],"weight":wanted["weight"],
        "groupIds":group_ids,"modelAccess":expected["modelAccess"],
        "supplier":wanted["supplier"],"manualStartsAt":start,"manualExpiresAt":end
    });
    if transport.is_object() {
        onboarding::request(host, transport, "/api/admin/accounts/update", update).await?;
    } else {
        crate::host::admin(host, "POST", "/api/admin/accounts/update", Some(update)).await?;
    }
    let after = detail(host, id).await?;
    let actual = settings(&after);
    // HTTP 时间统一为 UTC，按时间点比较以接受等价 RFC 3339 表示
    for (key, value) in [("manualStartsAt", &start), ("manualExpiresAt", &end)] {
        let parsed = actual[key]
            .as_str()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok());
        if parsed != chrono::DateTime::parse_from_rfc3339(value).ok() {
            return Err(fault("导入起止时间读回不一致，账号保持暂停"));
        }
        crate::json::set(&mut wanted, key, actual[key].clone());
    }
    if actual != wanted || after["_credentialRevision"].as_u64() != Some(revision) {
        return Err(fault("导入邮箱、供应商或账号配置读回不一致，账号保持暂停"));
    }
    Ok(wanted)
}

fn scheduling(expected: &Value, proof: &Value) -> Result<(u64, u64), PluginFault> {
    if !supported(expected) {
        return Err(fault("导入套餐不适用共享权重策略"));
    }
    if expected["planType"].as_str().is_some_and(|p| {
        p.trim()
            .eq_ignore_ascii_case(crate::plans::BUSINESS_PROLITE)
    }) {
        return Ok((10, 20));
    }
    if proof.get("importWeight").is_none_or(Value::is_null) {
        return Err(fault(
            "Pro/ProLite 每日权重未接入原生通道，账号保持暂停，请手工设置并发与权重后启用",
        ));
    }
    let receipt = &proof["importWeight"];
    let prolite = expected["planType"]
        .as_str()
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("prolite"));
    let (sequence, start) = if prolite {
        ("prolite", 100u64)
    } else {
        ("pro", 50u64)
    };
    let start = if prolite && receipt["sequence"] == "legacy" && receipt["start"] == 100 {
        100
    } else if receipt["sequence"] == sequence && receipt["start"].as_u64() == Some(start) {
        start
    } else {
        return Err(fault("导入权重序列不匹配，账号保持暂停"));
    };
    let ordinal = receipt["ordinal"].as_u64().filter(|n| *n > 0);
    let weight = receipt["weight"]
        .as_u64()
        .filter(|w| (1..=start).contains(w))
        .filter(|w| {
            receipt["timezone"] == "Asia/Shanghai"
                && ordinal.is_some_and(|n| *w == (start + 1).saturating_sub(n).max(1))
        })
        .ok_or_else(|| fault("每日共享权重回执无效，账号保持暂停"))?;
    Ok((50, weight))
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
    fn import_expiry_is_exactly_thirty_days_from_the_persisted_start() {
        for date in ["2026-01-31T23:59:59+08:00", "2028-02-01T00:00:00Z"] {
            let start = chrono::DateTime::parse_from_rfc3339(date).unwrap();
            let (a, b) = import_dates(start.timestamp_millis() as u64).unwrap();
            assert_eq!(chrono::DateTime::parse_from_rfc3339(&a).unwrap(), start);
            assert_eq!(
                chrono::DateTime::parse_from_rfc3339(&b).unwrap() - start,
                chrono::Duration::days(30)
            );
        }
        assert!(import_dates(u64::MAX).is_err());
    }

    #[test]
    fn split_import_plans_require_matching_weight_receipts() {
        for (plan, start) in [("pro", 50u64), ("prolite", 100)] {
            let expected = json!({"planType":plan});
            for ordinal in [1u64, 2, 50, 100, 105] {
                let weight = (start + 1).saturating_sub(ordinal).max(1);
                let receipt = json!({"weight":weight,"ordinal":ordinal,"timezone":"Asia/Shanghai","sequence":plan,"start":start});
                assert_eq!(
                    scheduling(&expected, &json!({"importWeight":receipt})).unwrap(),
                    (50, weight)
                );
            }
            let legacy = json!({"weight":99,"ordinal":2,"timezone":"Asia/Shanghai","sequence":"legacy","start":100});
            assert_eq!(
                scheduling(&expected, &json!({"importWeight":legacy})).ok(),
                (plan == "prolite").then_some((50, 99))
            );
            for receipt in [
                json!({}),
                json!({"weight":start,"ordinal":2,"timezone":"Asia/Shanghai","sequence":plan,"start":start}),
                json!({"weight":start,"ordinal":1,"timezone":"UTC","sequence":plan,"start":start}),
                json!({"weight":start,"ordinal":0,"timezone":"Asia/Shanghai","sequence":plan,"start":start}),
                json!({"weight":start,"ordinal":1,"timezone":"Asia/Shanghai","sequence":"other","start":start}),
            ] {
                assert!(scheduling(&expected, &json!({"importWeight":receipt})).is_err());
            }
        }
    }

    #[test]
    fn pro_import_reuses_valid_weight_from_an_existing_batch_receipt() {
        let expected = json!({"planType":"pro"});
        let proof = json!({"importWeight":{"weight":49,"ordinal":2,"timezone":"Asia/Shanghai","sequence":"pro","start":50,"batchId":"12345678-1234-4234-9234-123456789012"}});
        assert_eq!(scheduling(&expected, &proof).unwrap(), (50, 49));
    }

    #[test]
    fn business_uses_fixed_weight_without_receipt() {
        assert_eq!(
            scheduling(
                &json!({"planType":"self_serve_business_prolite"}),
                &json!({})
            )
            .unwrap(),
            (10, 20)
        );
    }

    #[test]
    fn import_profile_and_default_groups_cover_expected_plans() {
        assert_eq!(
            default_profile(&json!({"planType":"free","email":"foo@gmx.com"})),
            Some(("GPT Free", None, None))
        );
        assert_eq!(
            default_profile(&json!({"planType":"Free","email":"Bar@Outlook.com"})),
            Some(("ChatGPT Image", Some(3), Some(1)))
        );
        assert_eq!(
            default_profile(&json!({"planType":" Plus ","email":"bar@outlook.com"})),
            Some(("GPT Pro", Some(5), Some(1)))
        );
        assert_eq!(
            default_profile(&json!({"planType":"pro","email":"bar@outlook.com"})),
            None
        );
        assert_eq!(
            default_profile(&json!({"planType":"free","email":"baz@gmail.com"})),
            None
        );
        for plan in [
            "pro",
            "Pro",
            " PRO ",
            "prolite",
            "ProLite",
            " ProLite ",
            "self_serve_business_prolite",
        ] {
            assert!(supported(&json!({"planType":plan})));
        }
        for plan in [
            "promax",
            "plus",
            "team",
            "business",
            "free",
            "go",
            "prolite-other",
            "pro-other",
            "",
        ] {
            assert!(!supported(&json!({"planType":plan})));
        }
        assert!(!supported(
            &json!({"name":"ProLite","groups":[{"name":"GPT Pro"}]})
        ));
    }
}
