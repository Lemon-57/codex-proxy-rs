//! 按平台与套餐覆盖默认账号并发的纯值规则；留空继承上级，0 表示显式不限

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::identity::ProviderKind;

use super::AccountConcurrency;

const MAX_PROVIDERS: usize = 64;
const MAX_PLANS_PER_PROVIDER: usize = 128;
const MAX_PLAN_KEY_LEN: usize = 128;

/// 单个平台的默认账号并发与套餐级并发覆盖
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderAccountConcurrencyDefaults {
    /// 平台级默认并发；`None` 继承全局默认，`Some(0)` 显式不限
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<u32>,
    /// 套餐级默认并发；键为小写规范化套餐标识，`0` 显式不限
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plans: BTreeMap<String, u32>,
}

impl ProviderAccountConcurrencyDefaults {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.plans.is_empty()
    }
}

/// 按平台和套餐覆盖默认账号并发；未配置时回退全局 `max_concurrent_per_account`
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountConcurrencyDefaults(BTreeMap<String, ProviderAccountConcurrencyDefaults>);

impl AccountConcurrencyDefaults {
    #[must_use]
    pub fn new(map: BTreeMap<String, ProviderAccountConcurrencyDefaults>) -> Self {
        Self(map)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0
            .values()
            .all(ProviderAccountConcurrencyDefaults::is_empty)
    }

    #[must_use]
    pub fn as_map(&self) -> &BTreeMap<String, ProviderAccountConcurrencyDefaults> {
        &self.0
    }

    /// 校验并返回键名规范化且移除空平台条目的副本
    pub fn normalized(&self) -> Result<Self, &'static str> {
        if self.0.len() > MAX_PROVIDERS {
            return Err("default_concurrency_rules");
        }
        let mut normalized = BTreeMap::new();
        for (raw_provider, entry) in &self.0 {
            let provider = raw_provider.trim().to_ascii_lowercase();
            if ProviderKind::new(provider.clone()).is_err() {
                return Err("default_concurrency_rules");
            }
            if entry.plans.len() > MAX_PLANS_PER_PROVIDER {
                return Err("default_concurrency_rules");
            }
            let mut plans = BTreeMap::new();
            for (raw_plan, &limit) in &entry.plans {
                let plan = raw_plan.trim().to_ascii_lowercase();
                if plan.is_empty()
                    || plan == "unknown"
                    || plan.len() > MAX_PLAN_KEY_LEN
                    || plan.chars().any(char::is_control)
                {
                    return Err("default_concurrency_rules");
                }
                if plans.insert(plan, limit).is_some() {
                    return Err("default_concurrency_rules");
                }
            }
            let clean = ProviderAccountConcurrencyDefaults {
                default: entry.default,
                plans,
            };
            if normalized.contains_key(&provider) {
                return Err("default_concurrency_rules");
            }
            if !clean.is_empty() {
                normalized.insert(provider, clean);
            }
        }
        Ok(Self(normalized))
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        self.normalized().map(|_| ())
    }

    /// 优先级：套餐默认 > 平台默认 > 全局默认；返回值 `0` 表示不限
    #[must_use]
    pub fn resolve_u32(
        &self,
        global_default: u32,
        provider_kind: &str,
        plan_type: Option<&str>,
    ) -> u32 {
        let provider = provider_kind.trim().to_ascii_lowercase();
        let entry = self.0.get(&provider).or_else(|| {
            self.0
                .iter()
                .find(|(key, _)| key.trim().eq_ignore_ascii_case(&provider))
                .map(|(_, value)| value)
        });
        let Some(entry) = entry else {
            return global_default;
        };
        if let Some(raw_plan) = plan_type {
            let plan = raw_plan.trim().to_ascii_lowercase();
            if !plan.is_empty() && plan != "unknown" {
                if let Some(limit) = lookup_plan(&entry.plans, &plan) {
                    return limit;
                }
                if provider == "openai"
                    && let Some(alias) = openai_plan_fallback_key(&plan)
                    && let Some(limit) = lookup_plan(&entry.plans, alias)
                {
                    return limit;
                }
            }
        }
        entry.default.unwrap_or(global_default)
    }

    #[must_use]
    pub fn resolve(
        &self,
        global_default: AccountConcurrency,
        provider_kind: &str,
        plan_type: Option<&str>,
    ) -> AccountConcurrency {
        AccountConcurrency::new(self.resolve_u32(global_default.get(), provider_kind, plan_type))
    }
}

fn lookup_plan(plans: &BTreeMap<String, u32>, normalized_key: &str) -> Option<u32> {
    plans.get(normalized_key).copied().or_else(|| {
        plans
            .iter()
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(normalized_key))
            .map(|(_, &value)| value)
    })
}

fn openai_plan_fallback_key(plan: &str) -> Option<&'static str> {
    match plan {
        "self_serve_business_usage_based" => Some("team"),
        "business" | "ent26" | "hc" | "enterprise_cbp_usage_based" => Some("enterprise"),
        "education" => Some("edu"),
        _ => None,
    }
}
