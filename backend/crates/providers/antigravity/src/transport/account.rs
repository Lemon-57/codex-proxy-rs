//! Cloud Code 账号套餐、分组额度与模型额度的原生合同

use super::{CloudCodeClient, client::control, failure::sent};
use gateway_admin::model::provider_credentials::AuthorizationVerification;
use gateway_core::error::{ProviderError, ProviderErrorKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountInfo {
    #[serde(rename = "cloudaicompanionProject", default)]
    pub(crate) project: String,
    pub(crate) paid_tier: Option<PaidTier>,
    pub(crate) current_tier: Option<Tier>,
    #[serde(default)]
    pub(crate) ineligible_tiers: Vec<IneligibleTier>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IneligibleTier {
    #[serde(default)]
    pub(crate) reason_code: Option<String>,
    #[serde(default)]
    pub(crate) reason_message: Option<String>,
    #[serde(default)]
    pub(crate) validation_error_message: Option<String>,
    #[serde(default)]
    pub(crate) validation_url: Option<String>,
    #[serde(default)]
    pub(crate) validation_learn_more_url: Option<String>,
}

// Desktop 将 paidTier 投影为 userStatus.userTier，显示其中的 description
#[derive(Deserialize)]
pub(crate) struct PaidTier {
    #[serde(flatten)]
    pub(crate) tier: Tier,
    pub(crate) description: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Tier {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(
        default,
        rename = "availableCredits",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub(crate) available_credits: Vec<Credit>,
}

pub(crate) const GOOGLE_ONE_AI: &str = "GOOGLE_ONE_AI";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Credit {
    #[serde(default)]
    credit_type: serde_json::Value,
    #[serde(default)]
    credit_amount: serde_json::Value,
    #[serde(default)]
    minimum_credit_amount_for_usage: serde_json::Value,
}

impl Credit {
    pub(crate) fn is_google_one(&self) -> bool {
        self.credit_type == GOOGLE_ONE_AI || self.credit_type.as_u64() == Some(1)
    }
    // protobuf 的 int64 通常编码成十进制字符串
    fn amount(value: &serde_json::Value) -> Option<u64> {
        let amount = value.as_i64().or_else(|| value.as_str()?.parse().ok())?;
        u64::try_from(amount).ok()
    }
    pub(crate) fn balance(&self) -> Option<u64> {
        Self::amount(&self.credit_amount)
    }
    pub(crate) fn usable(&self) -> bool {
        let minimum = if self.minimum_credit_amount_for_usage.is_null() {
            Some(0)
        } else {
            Self::amount(&self.minimum_credit_amount_for_usage)
        };
        self.balance()
            .zip(minimum)
            .is_some_and(|(balance, minimum)| balance > 0 && balance >= minimum)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelQuota {
    pub(crate) remaining_fraction: Option<serde_json::Number>,
    pub(crate) reset_time: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct QuotaSummary {
    pub(crate) groups: Vec<QuotaGroup>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaGroup {
    #[serde(skip_serializing)]
    pub(crate) description: Option<String>,
    pub(crate) display_name: String,
    // Workspace 的说明性分组可以没有额度桶
    #[serde(default)]
    pub(crate) buckets: Vec<QuotaBucket>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaBucket {
    pub(crate) bucket_id: String,
    pub(crate) display_name: String,
    pub(crate) window: String,
    #[serde(flatten)]
    pub(crate) quota: ModelQuota,
}

impl CloudCodeClient {
    pub(crate) async fn account_info(&self, token: &str) -> Result<AccountInfo, ProviderError> {
        let info = self.account_info_with_eligibility(token).await?;
        if info.project.trim().is_empty() {
            return Err(sent(ProviderErrorKind::Protocol));
        }
        Ok(info)
    }

    pub(crate) async fn account_info_with_eligibility(
        &self,
        token: &str,
    ) -> Result<AccountInfo, ProviderError> {
        let metadata = match self.client_kind {
            crate::profile::ClientKind::Cli => json!({"ideType":"ANTIGRAVITY"}),
            crate::profile::ClientKind::Desktop => json!({}),
        };
        let info: AccountInfo = control(
            self.post("loadCodeAssist", token)
                .timeout(std::time::Duration::from_secs(15))
                .json(&json!({"metadata":metadata})),
            token,
        )
        .await?;
        let project = &info.project;
        if project.len() > 255 || project.chars().any(char::is_control) {
            return Err(sent(ProviderErrorKind::Protocol));
        }
        Ok(info)
    }

    pub(crate) async fn quota_summary(
        &self,
        token: &str,
        project: &str,
    ) -> Result<QuotaSummary, ProviderError> {
        control(
            self.post("retrieveUserQuotaSummary", token)
                .timeout(std::time::Duration::from_secs(15))
                .json(&json!({"project":project})),
            token,
        )
        .await
    }
}

impl AccountInfo {
    pub(crate) fn validation_challenge(&self) -> Option<AuthorizationVerification> {
        let preferred = self.ineligible_tiers.iter().find(|tier| {
            tier.reason_code.as_deref() == Some("VALIDATION_REQUIRED")
                && tier
                    .validation_url
                    .as_deref()
                    .and_then(safe_google_https_url)
                    .is_some()
        });
        let tier = preferred.or_else(|| {
            self.ineligible_tiers.iter().find(|tier| {
                tier.validation_url
                    .as_deref()
                    .and_then(safe_google_https_url)
                    .is_some()
            })
        })?;
        let url = safe_google_https_url(tier.validation_url.as_deref()?)?;
        let message = clean_text(
            tier.validation_error_message
                .as_deref()
                .or(tier.reason_message.as_deref()),
        );
        let learn_more_url = tier
            .validation_learn_more_url
            .as_deref()
            .and_then(safe_google_https_url);
        let reason_code = clean_text(tier.reason_code.as_deref());
        Some(AuthorizationVerification {
            url,
            message,
            learn_more_url,
            reason_code,
        })
    }
}

pub(crate) fn validation_challenge_from_error(
    error: &ProviderError,
) -> Option<AuthorizationVerification> {
    let raw = error.raw_upstream_error()?.as_str();
    let document: Value = serde_json::from_str(raw).ok()?;
    let err = super::failure::google_error(&document)?;
    validation_challenge_from_document(err)
}

pub(super) fn validation_challenge_from_document(err: &Value) -> Option<AuthorizationVerification> {
    let top_message = clean_text(err.get("message").and_then(Value::as_str));
    let details = err.get("details")?.as_array()?;
    let mut reason_code = None;
    let mut url = None;
    let mut message = None;
    let mut learn_more_url = None;
    for detail in details {
        match detail.get("@type").and_then(Value::as_str) {
            Some("type.googleapis.com/google.rpc.ErrorInfo") => {
                let reason = clean_text(detail.get("reason").and_then(Value::as_str));
                let metadata = detail.get("metadata").and_then(Value::as_object);
                let candidate_url = metadata
                    .and_then(|map| map.get("validation_url"))
                    .and_then(Value::as_str)
                    .and_then(safe_google_https_url);
                if reason.as_deref() == Some("VALIDATION_REQUIRED") || candidate_url.is_some() {
                    reason_code = reason.or(reason_code);
                    url = candidate_url.or(url);
                    message = metadata
                        .and_then(|map| map.get("validation_error_message"))
                        .and_then(Value::as_str)
                        .and_then(|text| clean_text(Some(text)))
                        .or(message);
                    learn_more_url = metadata
                        .and_then(|map| map.get("validation_learn_more_url"))
                        .and_then(Value::as_str)
                        .and_then(safe_google_https_url)
                        .or(learn_more_url);
                }
            }
            Some("type.googleapis.com/google.rpc.Help") => {
                if let Some(links) = detail.get("links").and_then(Value::as_array) {
                    for link in links {
                        let Some(link_url) = link
                            .get("url")
                            .and_then(Value::as_str)
                            .and_then(safe_google_https_url)
                        else {
                            continue;
                        };
                        let is_accounts = url::Url::parse(&link_url)
                            .ok()
                            .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
                            .is_some_and(|host| host == "accounts.google.com");
                        if is_accounts && url.is_none() {
                            url = Some(link_url);
                        } else if !is_accounts && learn_more_url.is_none() {
                            learn_more_url = Some(link_url);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let url = url?;
    Some(AuthorizationVerification {
        url,
        message: message.or(top_message),
        learn_more_url,
        reason_code,
    })
}

fn clean_text(value: Option<&str>) -> Option<String> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    let end = text.floor_char_boundary(512.min(text.len()));
    Some(text[..end].to_owned())
}

pub(super) fn safe_google_https_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "forms.gle" || host.ends_with(".google.com") {
        Some(parsed.into())
    } else {
        None
    }
}
