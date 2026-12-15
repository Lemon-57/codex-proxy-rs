//! 独立持久化自动开关与并发配置，控制请求不等待登录与目录扫描锁
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]

use crate::host::fault;
use crate::sdk::{
    PluginFault,
    call::host::{StateGetResult, StatePutResult},
    client::HostClient,
};
use serde_json::{Value, json};

pub const DEFAULT_CONCURRENCY: usize = 6;
pub const MIN_CONCURRENCY: usize = 1;
pub const MAX_CONCURRENCY: usize = 16;

pub fn normalize_concurrency(value: Option<u64>) -> usize {
    value
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| (MIN_CONCURRENCY..=MAX_CONCURRENCY).contains(v))
        .unwrap_or(DEFAULT_CONCURRENCY)
}

pub fn validate_concurrency(value: usize) -> Result<usize, PluginFault> {
    if !(MIN_CONCURRENCY..=MAX_CONCURRENCY).contains(&value) {
        return Err(fault("并发数须为 1 至 16 之间的整数"));
    }
    Ok(value)
}

async fn read(host: &HostClient) -> Result<StateGetResult, PluginFault> {
    let reply = host
        .call(
            "host.state.get",
            json!({"namespace":"reauth-manager","key":"automation-switch"}),
            vec![],
        )
        .await
        .map_err(|e| e.into_plugin_fault())?;
    serde_json::from_value(reply.result).map_err(|_| fault("自动授权开关读取失败"))
}

pub async fn enabled(host: &HostClient, legacy: bool) -> Result<bool, PluginFault> {
    match read(host).await?.record {
        Some(record) => record.value["enabled"]
            .as_bool()
            .ok_or_else(|| fault("自动授权开关格式无效")),
        None => Ok(legacy),
    }
}

pub async fn concurrency(host: &HostClient, default_value: usize) -> Result<usize, PluginFault> {
    let fallback = default_value.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);
    match read(host).await?.record {
        Some(record) => Ok(record.value["concurrency"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| (MIN_CONCURRENCY..=MAX_CONCURRENCY).contains(v))
            .unwrap_or(fallback)),
        None => Ok(fallback),
    }
}

fn merged_value(existing: Option<&Value>, enabled: bool, concurrency: Option<usize>) -> Value {
    let mut value = json!({"enabled": enabled});
    let resolved_concurrency = concurrency.or_else(|| {
        existing
            .and_then(|v| v["concurrency"].as_u64())
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| (MIN_CONCURRENCY..=MAX_CONCURRENCY).contains(v))
    });
    if let Some(c) = resolved_concurrency {
        crate::json::set(&mut value, "concurrency", json!(c));
    }
    value
}

pub async fn set(host: &HostClient, enabled: bool) -> Result<(), PluginFault> {
    let current = read(host).await?;
    let existing = current.record.as_ref().map(|r| &r.value);
    let value = merged_value(existing, enabled, None);
    let reply = host.call("host.state.put", json!({"namespace":"reauth-manager","key":"automation-switch","value":value,"expected_version":current.record.map(|r| r.version)}), vec![])
        .await.map_err(|e| e.into_plugin_fault())?;
    let _: StatePutResult =
        serde_json::from_value(reply.result).map_err(|_| fault("自动授权开关保存结果无效"))?;
    Ok(())
}

pub async fn set_concurrency(
    host: &HostClient,
    concurrency_value: usize,
    legacy_enabled: bool,
) -> Result<usize, PluginFault> {
    let validated = validate_concurrency(concurrency_value)?;
    let current = read(host).await?;
    let enabled_value = current
        .record
        .as_ref()
        .and_then(|r| r.value["enabled"].as_bool())
        .unwrap_or(legacy_enabled);
    let value = merged_value(
        current.record.as_ref().map(|r| &r.value),
        enabled_value,
        Some(validated),
    );
    let reply = host
        .call(
            "host.state.put",
            json!({"namespace":"reauth-manager","key":"automation-switch","value":value,"expected_version":current.record.map(|r| r.version)}),
            vec![],
        )
        .await
        .map_err(|e| e.into_plugin_fault())?;
    let _: StatePutResult =
        serde_json::from_value(reply.result).map_err(|_| fault("并发设置保存结果无效"))?;
    Ok(validated)
}

pub async fn handle(
    call: crate::sdk::client::TypedCall<crate::sdk::call::management::ManagementRequest>,
    default_concurrency: usize,
) -> Result<serde_json::Value, PluginFault> {
    match (call.request.method.as_str(), call.request.path.as_str()) {
        ("GET", "api/jobs") if call.payload.is_empty() => {}
        ("POST", "api/automation") => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Configure {
                enabled: bool,
            }
            let request: Configure =
                serde_json::from_slice(&call.payload).map_err(|_| fault("自动授权设置无效"))?;
            set(&call.host, request.enabled).await?;
        }
        ("POST", "api/concurrency") => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ConfigureConcurrency {
                concurrency: usize,
            }
            let request: ConfigureConcurrency =
                serde_json::from_slice(&call.payload).map_err(|_| fault("并发数设置参数无效"))?;
            let (queue, _) = crate::host::load(&call.host).await?;
            set_concurrency(&call.host, request.concurrency, queue.automation.enabled).await?;
        }
        _ => return Err(fault("自动授权控制请求无效")),
    }
    let (queue, _) = crate::host::load(&call.host).await?;
    crate::queue_payload(&call.host, &queue, None, default_concurrency).await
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
    fn concurrency_bounds_and_switch_merge_preserve_both_fields() {
        assert_eq!(normalize_concurrency(None), DEFAULT_CONCURRENCY);
        assert_eq!(normalize_concurrency(Some(0)), DEFAULT_CONCURRENCY);
        assert_eq!(normalize_concurrency(Some(17)), DEFAULT_CONCURRENCY);
        assert_eq!(normalize_concurrency(Some(1)), 1);
        assert_eq!(normalize_concurrency(Some(16)), 16);
        assert!(validate_concurrency(0).is_err());
        assert!(validate_concurrency(17).is_err());
        assert_eq!(validate_concurrency(8).unwrap(), 8);
        let first = merged_value(None, true, Some(8));
        assert_eq!(first, json!({"enabled": true, "concurrency": 8}));
        let kept = merged_value(Some(&first), false, None);
        assert_eq!(kept, json!({"enabled": false, "concurrency": 8}));
    }
}
