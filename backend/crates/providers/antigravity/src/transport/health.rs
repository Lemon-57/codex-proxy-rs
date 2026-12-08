//! Account health classes established by a complete Cloud Code HTTP error.

use gateway_core::{
    account::{
        AccountErrorReason as Reason, AccountStateChange, ProviderAccount, ProviderAccountStore,
    },
    error::{ProviderError, StoreErrorKind},
    upstream::UpstreamSendState,
};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::OnceLock,
    time::{Duration, SystemTime},
};

use super::{
    account::{safe_google_https_url, validation_challenge_from_document},
    failure::google_error,
};

const HEALTH_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
pub(crate) struct HealthMarkGate(Option<PathBuf>);

impl HealthMarkGate {
    pub(crate) fn for_path(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn from_env() -> Self {
        static GATE: OnceLock<HealthMarkGate> = OnceLock::new();
        GATE.get_or_init(|| {
            let gate = std::env::var_os("CPR_AGY_HEALTH_MARKS_ENABLE_FILE")
                .filter(|path| !path.to_string_lossy().trim().is_empty())
                .map(|path| Self::for_path(path.into()))
                .unwrap_or_default();
            tracing::info!(
                enable_file_configured = gate.0.is_some(),
                "Antigravity account health mark gate configured"
            );
            gate
        })
        .clone()
    }
}

pub(crate) struct AccountHealthFailure {
    pub(crate) reason: Reason,
    pub(crate) message: String,
}

impl AccountHealthFailure {
    pub(crate) fn validation(message: Option<&str>, url: Option<&str>, secrets: &[&str]) -> Self {
        Self {
            reason: Reason::AccountUnverified,
            message: format_message(
                "Google 403 VALIDATION_REQUIRED: ",
                message.unwrap_or("Verify your account to continue."),
                200,
                " Verify: ",
                url,
                secrets,
            ),
        }
    }
}

pub(crate) fn classify_generation(
    authentication_kind: &str,
    error: &ProviderError,
    model: &str,
    secrets: &[&str],
) -> Option<AccountHealthFailure> {
    let status = error.upstream_status()?;
    if authentication_kind != "oauth"
        || error.send_state() != UpstreamSendState::Sent
        || !matches!(status, 403 | 404)
    {
        return None;
    }
    let raw = error.raw_upstream_error().filter(|raw| raw.is_complete())?;
    let document: Value = serde_json::from_str(raw.as_str()).ok()?;
    let error = google_error(&document)?;
    if error["code"].as_u64()? != u64::from(status) {
        return None;
    }
    let message = error["message"].as_str()?;
    if status == 404 {
        if error["status"] != "NOT_FOUND" {
            return None;
        }
        // Persist only usable upstream model identifiers, excluding credentials and URLs.
        let model = if !model.is_empty()
            && model.len() <= 256
            && model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
            && !model.contains("://")
            && !contains_secret(model, secrets)
        {
            model
        } else {
            ""
        };
        return Some(AccountHealthFailure {
            reason: Reason::UpstreamNotFound,
            message: format!("Google 404 NOT_FOUND ({model}): Requested entity was not found."),
        });
    }
    let infos = || {
        error["details"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|detail| detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo")
    };
    let tos = infos().find(|detail| {
        detail["reason"] == "TOS_VIOLATION" && detail["domain"] == "cloudcode-pa.googleapis.com"
    });
    if tos.is_some()
        || (error["status"] == "PERMISSION_DENIED"
            && message
                .to_ascii_lowercase()
                .contains("violation of terms of service"))
    {
        let appeal = tos
            .or_else(|| infos().find(|detail| detail["metadata"]["appeal_url"].is_string()))
            .and_then(|detail| detail["metadata"]["appeal_url"].as_str());
        return Some(AccountHealthFailure {
            reason: Reason::AccountBanned,
            message: format_message(
                "Google 403 TOS_VIOLATION: ",
                message,
                240,
                " Appeal: ",
                appeal,
                secrets,
            ),
        });
    }
    let info = infos().find(|detail| {
        detail["reason"] == "VALIDATION_REQUIRED"
            || detail["metadata"]["validation_url"].is_string()
    })?;
    let challenge = validation_challenge_from_document(error);
    Some(AccountHealthFailure::validation(
        challenge
            .as_ref()
            .and_then(|challenge| challenge.message.as_deref())
            .or_else(|| info["metadata"]["validation_error_message"].as_str())
            .or(Some(message)),
        challenge.as_ref().map(|challenge| challenge.url.as_str()),
        secrets,
    ))
}

fn contains_secret(text: &str, secrets: &[&str]) -> bool {
    secrets
        .iter()
        .any(|secret| !secret.is_empty() && text.contains(secret))
}

fn format_message(
    prefix: &str,
    text: &str,
    limit: usize,
    link_label: &str,
    link: Option<&str>,
    secrets: &[&str],
) -> String {
    let mut text = text.to_owned();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret, "[redacted]");
    }
    let text = text
        .split_whitespace()
        .map(|word| if word.contains("://") { "[link]" } else { word })
        .collect::<Vec<_>>()
        .join(" ");
    let link = link.and_then(safe_google_https_url).filter(|url| {
        !contains_secret(url, secrets)
            && prefix.len() + link_label.len() + url.chars().count() <= 500
    });
    let text_limit = link.as_ref().map_or(limit, |url| {
        limit.min(500 - prefix.len() - link_label.len() - url.chars().count())
    });
    let text: String = text.chars().take(text_limit).collect();
    let mut message = format!("{prefix}{}", text.trim_end());
    if let Some(link) = link {
        message.push_str(link_label);
        message.push_str(&link);
    }
    message
}

/// 账号已带同类健康标记时，通用拒绝不能覆盖其中的验证链接、申诉链接与标记时间
pub(crate) fn has_health_mark(account: &ProviderAccount, reason: Reason) -> bool {
    account.last_error_reason() == Some(reason)
        && reason.antigravity_health_state() == Some(account.credential_state())
}

pub(crate) async fn mark_health(
    store: &dyn ProviderAccountStore,
    gate: &HealthMarkGate,
    account: &ProviderAccount,
    health: AccountHealthFailure,
    observed_at: SystemTime,
) {
    let Some(credential_state) = health.reason.antigravity_health_state() else {
        return;
    };
    let class = health.reason.as_str();
    let result = tokio::time::timeout(HEALTH_WRITE_TIMEOUT, async {
        if let Some(path) = &gate.0
            && !tokio::fs::try_exists(path).await.unwrap_or(false)
        {
            tracing::info!(
                account_id = account.id().as_str(),
                class,
                "Antigravity account health mark deferred"
            );
            return Ok(());
        }
        match store
            .apply_state_change(AccountStateChange {
                account_id: account.id().clone(),
                expected_revision: account.revision(),
                credential_state,
                observed_at,
                error_reason: Some(health.reason),
                message: Some(health.message),
            })
            .await
        {
            Ok(()) => tracing::info!(
                account_id = account.id().as_str(),
                class,
                "Antigravity account health marked"
            ),
            Err(error) if error.kind() == StoreErrorKind::Conflict => {}
            Err(error) => return Err(error),
        }
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(_)) => tracing::warn!(
            account_id = account.id().as_str(),
            class,
            "Antigravity account health mark failed"
        ),
        Err(_) => tracing::warn!(
            account_id = account.id().as_str(),
            class,
            "Antigravity account health mark timed out"
        ),
    }
}

pub(crate) async fn clear_health(
    store: &dyn ProviderAccountStore,
    account: &ProviderAccount,
    reason: Reason,
    observed_at: SystemTime,
) {
    let result = tokio::time::timeout(
        HEALTH_WRITE_TIMEOUT,
        store.clear_antigravity_health(account.id(), account.revision(), reason, observed_at),
    )
    .await;
    if !matches!(result, Ok(Ok(_))) {
        tracing::warn!(
            account_id = account.id().as_str(),
            class = reason.as_str(),
            "Antigravity account health clear failed"
        );
    }
}
