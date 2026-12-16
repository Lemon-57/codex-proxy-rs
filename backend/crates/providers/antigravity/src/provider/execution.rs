//! 冻结账号事实后返回惰性出站流，等待 Core 完成范围检查再发送

use super::{AntigravityProvider, candidates::Project};
use crate::transport::unsent;
use futures::StreamExt;
use gateway_core::{
    account::AccountEligibilityPolicy,
    engine::{
        AttemptContext,
        provider::{
            ProviderCallMetadata, ProviderRequest, ProviderSelectionObservation, ProviderStream,
        },
    },
    error::{ProviderError, ProviderErrorKind as Kind},
    operation::Operation,
    upstream::{UpstreamSendState, UpstreamTransport},
};
use gateway_protocol::{chat_completions::CHAT_PROTOCOL, genai::GENAI_PROTOCOL};
use std::{
    sync::Arc,
    time::{Instant, SystemTime},
};

enum Resource {
    CloudCode(crate::transport::CloudCodeClient),
    GenAi(crate::transport::GenAiClient),
}

impl AntigravityProvider {
    pub(super) async fn execute_native(
        self: Arc<Self>,
        request: ProviderRequest,
        ctx: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        match request.operation() {
            Operation::Generate(_)
                if matches!(
                    request.operation().protocol(),
                    GENAI_PROTOCOL | CHAT_PROTOCOL
                ) => {}
            Operation::CountTokens(count)
                if matches!(count.payload().protocol(), GENAI_PROTOCOL | "token-count") => {}
            _ => return Err(unsent(Kind::Unsupported)),
        }
        let model = request
            .candidate()
            .upstream_model()
            .cloned()
            .ok_or_else(|| unsent(Kind::InvalidRequest))?;
        let started = Instant::now();
        let affinity =
            super::affinity::session_key(request.operation(), ctx.client_api_key_ref(), &model);
        let search = request.candidate().uses_dedicated_web_search();
        let guard_policy = self.refusal_guard_policy;
        let rewrite_version =
            super::refusal_guard::rewrite_profile_version(self.tuning.wire_compat);
        // 选号前护栏：入站已是原生 GenAI 的生成请求在占用账号与并发租约前先判定，
        // 强制拒绝时零账号/配额查询、零租约占用
        let is_diagnostic_probe = matches!(
            ctx.account_eligibility(),
            AccountEligibilityPolicy::BypassForDiagnostic
                | AccountEligibilityPolicy::AntigravityHealthRecheck
        );
        let pre_selection_guard = if !search
            && !is_diagnostic_probe
            && (guard_policy.shadow_enabled || guard_policy.enforce_enabled)
            && let Some(inputs) =
                super::refusal_guard::GuardInputs::from_operation(request.operation())
        {
            let key = inputs.key_with_version(
                ctx.client_api_key_ref().as_str(),
                self.kind.as_str(),
                model.as_str(),
                rewrite_version,
            );
            let probe_generation = match self
                .refusal_guard
                .check_or_acquire_probe(
                    &self.kind,
                    &key.tenant_hash,
                    &key.content_hmac,
                    super::refusal_guard::REFUSAL_GUARD_PROBE_LEASE,
                )
                .await
            {
                Ok(gateway_core::provider_ports::RefusalGuardDecision::Probe { generation }) => {
                    Some(generation)
                }
                Ok(gateway_core::provider_ports::RefusalGuardDecision::Reject {
                    retry_after,
                    ..
                }) if guard_policy.enforce_enabled => {
                    return Err(crate::transport::local_guard_429(retry_after));
                }
                // Allow、仅影子模式的 Reject 与 Redis 故障（fail-open）均放行
                _ => None,
            };
            Some(super::refusal_guard::PreSelectionGuard {
                key,
                probe_generation,
            })
        } else {
            None
        };
        let method = if matches!(request.operation(), Operation::CountTokens(_)) {
            "countTokens"
        } else {
            "generateContent"
        };
        let selected = self
            .select_account(&model, &ctx, affinity.as_ref(), search, method)
            .await?;
        let selection = ProviderSelectionObservation::new(
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            selected.capacity,
        );
        let native_api = matches!(
            selected.material,
            crate::credential::Authentication::ApiKey(_)
        );
        let profile = ctx
            .request_profile()
            .map(crate::profile::ClientProfile::from_frozen)
            .transpose()
            .map_err(|e| unsent(Kind::ProviderInfrastructureUnavailable).with_source(e))?
            .unwrap_or_else(|| crate::profile::default_profile(&self.release));
        let metadata = ProviderCallMetadata::new(
            self.kind.clone(),
            model.clone(),
            selected.account.id().clone(),
            UpstreamTransport::new("http")
                .map_err(|_| unsent(Kind::ProviderInfrastructureUnavailable))?,
        )
        .with_credential_revision(selected.account.revision())
        .with_selection_observation(selection)
        .with_account_snapshot(Some(selected.snapshot));
        let cancellation = ctx.cancellation().clone();
        let deadline = ctx.deadline();
        let started_at = ctx.timing_started_at();
        let eligibility = ctx.account_eligibility();
        let records_account_feedback =
            eligibility.allows_account_state_mutation(selected.account.enabled());
        let stats = records_account_feedback.then(|| self.feedback.clone());
        let feedback = self.clone();
        let refusal_guard = self.refusal_guard.clone();
        let provider_kind = self.kind.clone();
        let client_key_ref = ctx.client_api_key_ref().to_owned();
        let pricing = crate::billing::effective_pricing(
            model.as_str(),
            ctx.pricing()
                .get(self.kind.as_str())
                .and_then(|models| models.get(model.as_str())),
        );
        let terminal_context = ctx.clone();
        let wire_compat = self.tuning.wire_compat;
        let account_pacing = self.tuning.account_pacing;
        let sample_include_body = self.tuning.sample_capture_include_body;
        let pacer = self.pacer.clone();
        let sample_capture = self.sample_capture.clone();
        let selected_account_id = selected.account.id().clone();
        ctx.execute_middleware(
            request.operation().clone(),
            self.kind.clone(),
            Some(model.as_str().to_owned()),
            selected.account.id().clone(),
            Box::new(move |operation, headers| Box::pin(async move {
                let requests_search = operation.requires_web_search() || (search && operation.is_native_web_search());
                if requests_search != search {
                    return Err(ProviderError::invalid_request("Middleware changed the required web search after model selection."));
                }
                // 在 Chat 翻译和原生请求构建前统一计算按账号隔离的会话键，防止切号分流时
                // Chat 路径把原绑定账号的 sessionId 写入新账号请求体
                let isolated_affinity = if native_api
                    || search
                    || is_diagnostic_probe
                    || matches!(operation, Operation::CountTokens(_))
                {
                    None
                } else {
                    affinity.as_ref().and_then(|key| {
                        let digest = super::refusal_guard::keyed_hmac_hex(
                            "agy-session-account/v1",
                            format!(
                                "{}\x1f{}",
                                selected_account_id.as_str(),
                                key.expose_to_store()
                            )
                            .as_bytes(),
                        );
                        gateway_core::provider_ports::ProviderSessionAffinityKey::try_new(digest)
                            .ok()
                    })
                };
                let mut pre_replay_body = None;
                let (operation, translator, count_translator) = if matches!(operation, Operation::CountTokens(_)) {
                    let (operation, translator) = super::count::prepare(operation, &terminal_context, native_api.then_some(model.as_str()))?;
                    (operation, None, translator)
                } else {
                    let session = isolated_affinity.as_ref();
                    // 缓存以入站会话、选中账号、凭据版本和项目为范围，出站 ID 另按账号派生
                    let replay = match (&selected.project, affinity.as_ref()) {
                        (Project::Catalog { project, .. }, Some(session))
                            if operation.protocol() == CHAT_PROTOCOL
                                && model.as_str().starts_with("gemini-")
                                && !is_diagnostic_probe
                                && !search =>
                        {
                            Some(super::chat_replay::Replay::new(
                                feedback.replay.clone(), session, &selected.account, project,
                            ))
                        }
                        _ => None,
                    };
                    // 护栏与样本使用客户端历史，避免账号私有的思考和签名改变判定或写入样本
                    if replay.is_some()
                        && (guard_policy.shadow_enabled || guard_policy.enforce_enabled || sample_capture.is_some())
                    {
                        let (unreplayed, _) = super::chat::prepare(
                            operation.clone(), &terminal_context, session, None,
                        )?;
                        pre_replay_body = Some(unreplayed.middleware_body().map_err(|_| unsent(Kind::InvalidRequest))?);
                    }
                    let (operation, translator) = super::chat::prepare(operation, &terminal_context, session, replay)?;
                    (operation, translator, None)
                };
                let mut headers = crate::transport::request_headers(&operation, headers, selected.account_switch, profile.passthrough);
                if !native_api {
                    // 会话头只参与入站亲和，OAuth 上游使用账号派生的正文会话
                    headers.retain(|header| {
                        !header.name().eq_ignore_ascii_case("x-http-session-id")
                            && !header.name().eq_ignore_ascii_case("x-session-id")
                    });
                }
                let resource = match &selected.material {
                    crate::credential::Authentication::OAuth(_) => {
                        Resource::CloudCode(feedback.clients.client(&feedback.origin, &selected.account, &profile, &headers)?)
                    }
                    crate::credential::Authentication::ApiKey(material) => Resource::GenAi(
                        feedback.clients.genai(material.base_url.clone(), &selected.account, &headers)?,
                    ),
                };
                if operation.protocol() != GENAI_PROTOCOL {
                    return Err(unsent(Kind::Unsupported));
                }
                let (counted, stream, pricing) = match &operation {
                    Operation::Generate(generate) => {
                        let payload = generate.protocol_payload();
                        (false, payload.context().get("stream").and_then(serde_json::Value::as_bool).unwrap_or(false),
                            pricing.filter(|_| crate::billing::supports_pricing_fields(payload.body())))
                    }
                    Operation::CountTokens(_) => (true, false, None),
                    _ => return Err(unsent(Kind::Unsupported)),
                };
                let body = operation.middleware_body().map_err(|_| unsent(Kind::InvalidRequest))?;
                let guard_body = pre_replay_body.as_deref().unwrap_or(&body);
                let translated_chat = translator.is_some();
                let trusted_tenant = match &operation {
                    Operation::Generate(generate) => generate
                        .protocol_payload()
                        .context()
                        .get("trusted_tenant_id")
                        .and_then(serde_json::Value::as_str)
                        .filter(|v| !v.trim().is_empty())
                        .map(str::to_owned),
                    _ => None,
                };
                let guard_eligible = !counted
                    && !search
                    && !is_diagnostic_probe
                    && (guard_policy.shadow_enabled || guard_policy.enforce_enabled);
                let guard_op_name = if stream { "streamGenerateContent" } else { "generateContent" };
                let guard_key = guard_eligible.then(|| {
                    let tenant_scope = trusted_tenant
                        .as_deref()
                        .unwrap_or(client_key_ref.as_str());
                    super::refusal_guard::build_guard_key(
                        tenant_scope,
                        provider_kind.as_str(),
                        model.as_str(),
                        guard_op_name,
                        rewrite_version,
                        guard_body,
                    )
                });
                // 中间件或 Chat 翻译未改变语义正文时沿用选号前判定，避免重复抢占单飞探针；
                // 正文已改写（或入站非原生 GenAI）时对最终正文执行二次护栏检查
                let pre_checked = pre_selection_guard.filter(|pre| {
                    guard_key.as_ref().is_some_and(|key| pre.matches(key))
                });
                // 会话标识按出站账号严格隔离，避免突发跨号分流时不同 Google 账号共享同一 sessionId；
                // 计数、独立搜索和诊断探针均不携带会话标识
                let carries_body_session = matches!(&operation, Operation::Generate(generate) if {
                    let body = generate.protocol_payload().body();
                    body.get("sessionId").is_some() || body.get("session_id").is_some()
                });
                let derived_session_id = if native_api || counted || search || is_diagnostic_probe {
                    None
                } else {
                    match isolated_affinity.as_ref() {
                        Some(key) => Some(super::affinity::upstream_session_id(key)),
                        None if wire_compat.normalize_wire_format || carries_body_session => {
                            let scope = trusted_tenant.as_deref().unwrap_or(client_key_ref.as_str());
                            let digest = super::refusal_guard::keyed_hmac_hex(
                                "agy-session-fallback/v1",
                                format!(
                                    "{}\x1f{scope}\x1f{}",
                                    selected_account_id.as_str(),
                                    model.as_str()
                                )
                                .as_bytes(),
                            );
                            gateway_core::provider_ports::ProviderSessionAffinityKey::try_new(
                                digest,
                            )
                            .ok()
                            .map(|isolated| super::affinity::upstream_session_id(&isolated))
                        }
                        None => None,
                    }
                };
                let mode = if search {
                    crate::transport::GenerateMode::WebSearch
                } else if translated_chat {
                    crate::transport::GenerateMode::Chat { stream }
                } else {
                    crate::transport::GenerateMode::from(stream)
                };
                let native_error = !translated_chat && count_translator.is_none();
                let events = async_stream::try_stream! {
                    let guard_body = pre_replay_body.as_deref().unwrap_or(&body);
                    if cancellation.is_cancelled() {
                        Err(unsent(Kind::Cancelled))?;
                    }
                    if deadline.is_elapsed() {
                        Err(unsent(Kind::Timeout))?;
                    }
                    let mut probe_generation: Option<u64> = None;
                    if let Some(pre) = pre_checked {
                        probe_generation = pre.probe_generation;
                    } else if let Some(ref key) = guard_key {
                        match refusal_guard
                            .check_or_acquire_probe(
                                &provider_kind,
                                &key.tenant_hash,
                                &key.content_hmac,
                                super::refusal_guard::REFUSAL_GUARD_PROBE_LEASE,
                            )
                            .await
                        {
                            Ok(gateway_core::provider_ports::RefusalGuardDecision::Allow) => {}
                            Ok(gateway_core::provider_ports::RefusalGuardDecision::Probe {
                                generation,
                            }) => {
                                probe_generation = Some(generation);
                            }
                            Ok(gateway_core::provider_ports::RefusalGuardDecision::Reject {
                                retry_after,
                                ..
                            }) => {
                                if guard_policy.enforce_enabled {
                                    Err(crate::transport::local_guard_429(retry_after))?;
                                }
                            }
                            Err(_) => {
                                // Redis 故障 fail-open
                            }
                        }
                    }
                    // 项目目录事实在发送前即可确定，固定探测的项目发现仍在可取消的发送阶段完成
                    let default_max_output_tokens = match &selected.project {
                        Project::Catalog { max_output_tokens, .. } => *max_output_tokens,
                        Project::Discover | Project::GenAi => None,
                    };
                    let gen_options = crate::transport::GenerateRequestOptions {
                        compat: wire_compat,
                        session_id: derived_session_id.as_deref(),
                        default_max_output_tokens,
                        is_diagnostic_probe,
                    };
                    let upstream_stream = !counted
                        && (matches!(
                            mode,
                            crate::transport::GenerateMode::Stream
                                | crate::transport::GenerateMode::Chat { stream: true }
                        ) || (!native_api && crate::transport::should_force_upstream_sse(
                            mode,
                            model.as_str(),
                            &body,
                            gen_options,
                        )));
                    let oauth_refresh_secret = match &selected.material {
                        crate::credential::Authentication::OAuth(material) => Some(material.tokens()[1].to_owned()),
                        crate::credential::Authentication::ApiKey(_) => None,
                    };
                    let record_failure = async |
                        error: ProviderError,
                        generation_sent_at: Option<(SystemTime, u64)>,
                        client_output_started: bool,
                        token: &str,
                    | {
                        let secrets = [token, oauth_refresh_secret.as_deref().unwrap_or_default()];
                        let health_failure = generation_sent_at.is_some_and(|send| {
                            // 已开始交付的 404 不证明该账号无法访问这个模型
                            (!client_output_started || error.upstream_status() != Some(404))
                                && feedback.record_generation_health(&selected.account, &model, eligibility, &error, send, &secrets)
                        });
                        let recorded = if health_failure {
                            // 健康契约规定账号访问失败的客户端文案，与 Core 通用权限提示区分
                            let error = error
                                .with_kind(Kind::PermissionDenied)
                                .with_account_access_message("The upstream account cannot access the service.")
                                .with_same_account_retry_blocked();
                            if client_output_started {
                                error.with_retry_prohibited()
                            } else {
                                error.with_replay_safe().with_pre_delivery_retry()
                            }
                        } else {
                            let observed_at = generation_sent_at.map_or_else(SystemTime::now, |(at, _)| at);
                            feedback.record_failure(&selected.account, &model, eligibility, error, observed_at, &secrets).await
                        };
                        let recorded = match eligibility {
                            AccountEligibilityPolicy::BypassForDiagnostic => {
                                crate::transport::connection_test_error(recorded, &secrets)
                            }
                            AccountEligibilityPolicy::Enforce => crate::transport::client_error(
                                recorded, &secrets, native_error, health_failure, client_output_started,
                            ),
                            _ => recorded,
                        };
                        // 裸 429 只让该账号短暂让位并留存有界脱敏样本，不冷却、不停用账号
                        if crate::transport::is_bare_generic_429(&recorded) && !is_diagnostic_probe {
                            pacer.record_bare_429(&selected_account_id, Instant::now());
                            if let Some(capture) = &sample_capture {
                                let fallback_key;
                                let key = match guard_key.as_ref() {
                                    Some(key) => key,
                                    None => {
                                        fallback_key = super::refusal_guard::build_guard_key(
                                            trusted_tenant.as_deref().unwrap_or(client_key_ref.as_str()),
                                            provider_kind.as_str(),
                                            model.as_str(),
                                            guard_op_name,
                                            rewrite_version,
                                            guard_body,
                                        );
                                        &fallback_key
                                    }
                                };
                                capture.try_capture(
                                    &super::pacing::Bare429Sample {
                                        model: model.as_str(),
                                        account_id: selected_account_id.as_str(),
                                        downstream_stream: stream,
                                        upstream_stream,
                                        compat: wire_compat,
                                        tenant_hash: &key.tenant_hash,
                                        content_hmac: &key.content_hmac,
                                        upstream_status: recorded.upstream_status(),
                                        upstream_error: recorded
                                            .raw_upstream_error()
                                            .map(gateway_core::error::RawUpstreamError::as_str),
                                        inbound_body: guard_body,
                                        include_body: sample_include_body,
                                        redact: &secrets,
                                    },
                                    || {
                                        super::refusal_guard::build_redacted_diagnostic_json_with_version(
                                            model.as_str(),
                                            guard_op_name,
                                            "upstream_bare_429",
                                            guard_body,
                                            &key.content_hmac,
                                            &key.tenant_hash,
                                            rewrite_version,
                                        )
                                    },
                                );
                            }
                        }
                        if crate::transport::is_bare_generic_429(&recorded)
                            && let Some(ref key) = guard_key
                        {
                            let _ = refusal_guard
                                .record_bare_429(
                                    &provider_kind,
                                    &key.tenant_hash,
                                    &key.content_hmac,
                                    &super::refusal_guard::REFUSAL_GUARD_LADDER_SECS,
                                    super::refusal_guard::REFUSAL_GUARD_MAX_TOTAL,
                                    super::refusal_guard::REFUSAL_GUARD_MAX_PER_TENANT,
                                )
                                .await;
                            let diag_guard = refusal_guard.clone();
                            let diag_kind = provider_kind.clone();
                            let diag_payload =
                                super::refusal_guard::build_redacted_diagnostic_json_with_version(
                                    model.as_str(),
                                    guard_op_name,
                                    "upstream_bare_429",
                                    guard_body,
                                    &key.content_hmac,
                                    &key.tenant_hash,
                                    rewrite_version,
                                );
                            tokio::spawn(async move {
                                let _ = diag_guard
                                    .append_redacted_diagnostic(
                                        &diag_kind,
                                        &diag_payload,
                                        super::refusal_guard::REFUSAL_DIAG_MAX_ENTRIES,
                                        super::refusal_guard::REFUSAL_DIAG_TTL,
                                    )
                                    .await;
                            });
                        }
                        recorded
                    };
                    // 单账号出站节拍按 FIFO 门控在发送前等待，仅在确认发起上游 HTTP 请求前提交槽位
                    let mut pacing_reservation =
                        if !counted && !is_diagnostic_probe && !account_pacing.is_zero() {
                            pacer
                                .wait_turn(
                                    &selected_account_id,
                                    account_pacing,
                                    &cancellation,
                                    deadline,
                                )
                                .await?
                        } else {
                            super::pacing::PacingReservation::noop()
                        };
                    let mut generation_sent_at = None;
                    let response = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => Err(ProviderError::new(Kind::Cancelled, UpstreamSendState::Ambiguous)),
                        _ = deadline.wait() => Err(ProviderError::new(Kind::Timeout, UpstreamSendState::Ambiguous)),
                        response = async {
                            let token = selected.material.token();
                            let resource = match &resource {
                                Resource::GenAi(resource) => {
                                    let action = if counted { "countTokens" } else if stream { "streamGenerateContent" } else { "generateContent" };
                                    pacing_reservation.commit();
                                    return resource.execute(model.as_str(), token, &body, action, &headers).await;
                                }
                                Resource::CloudCode(resource) => resource,
                            };
                            if counted {
                                return resource.count_tokens(token, &body, &headers).await;
                            }
                            let discovered_project;
                            let project = match &selected.project {
                                Project::Catalog { project, .. } => project,
                                // 固定探测使用该账号实际授权的项目，包括尚无公开目录的停用账号
                                Project::Discover => {
                                    discovered_project = resource.account_info(token).await?.project;
                                    &discovered_project
                                }
                                Project::GenAi => return Err(unsent(Kind::ProviderInfrastructureUnavailable)),
                            };
                            pacing_reservation.commit();
                            generation_sent_at = Some((SystemTime::now(), super::health::next_send_seq()));
                            resource
                                .generate_with_options(project, model.as_str(), token, &body, mode, &headers, gen_options)
                                .await
                        } => response,
                    };
                    let response = match response {
                        Ok(response) => response,
                        Err(error) => {
                            Err(record_failure(error, generation_sent_at, false, selected.material.token()).await)?
                        }
                    };
                    if eligibility == AccountEligibilityPolicy::AntigravityHealthRecheck
                        && response.status() != reqwest::StatusCode::OK
                    {
                        Err(crate::transport::sent(Kind::Protocol).with_status(response.status().as_u16()))?;
                    }
                    let generation_ok = !counted && response.status() == reqwest::StatusCode::OK;
                    let mut model_success = generation_sent_at.filter(|_| generation_ok);
                    let mut health_clear = generation_sent_at.filter(|_| generation_ok).map(|(observed_at, _)| observed_at)
                        .zip(selected.account.last_error_reason())
                        .filter(|(_, reason)| (records_account_feedback
                            || eligibility == AccountEligibilityPolicy::BypassForDiagnostic)
                            && reason.antigravity_health_state() == Some(selected.account.credential_state()));
                    let response_token = selected.material.token().to_owned();
                    let context = crate::transport::ResponseContext {
                        stream, model: model.clone(), deadline, cancel: cancellation,
                        token: selected.material.into_token(), pricing, started_at,
                    };
                    let mut events: gateway_core::engine::provider::EventStream = if counted {
                        Box::pin(crate::transport::count_events(response, context))
                    } else if native_api {
                        Box::pin(crate::transport::genai_events(response, context))
                    } else if upstream_stream && !stream {
                        Box::pin(crate::transport::events_from_upstream(response, context, upstream_stream))
                    } else {
                        Box::pin(crate::transport::events(response, context))
                    };
                    let mut saw_terminal_completed = false;
                    let mut client_output_started = false;
                    while let Some(event) = events.next().await {
                        let event = match event {
                            Ok(event) => event,
                            Err(error) => Err(record_failure(error, generation_sent_at, client_output_started, &response_token).await)?,
                        };
                        if event.has_client_event() {
                            client_output_started = true;
                            // HTTP 200 封套也可能只含拒绝，以首个生成事件确认模型可用
                            if let Some((_, send_seq)) = model_success.take() {
                                feedback.record_generation_success(&model, &selected_account_id, send_seq);
                            }
                        }
                        if event.canonical_facts().iter().any(|fact| {
                            matches!(fact, gateway_core::event::GatewayEvent::Completed(_))
                        }) {
                            saw_terminal_completed = true;
                            if let Some((observed_at, reason)) = health_clear.take() {
                                feedback.clear_generation_health(&selected.account, reason, observed_at);
                            }
                        }
                        yield event;
                    }
                    // 仅当完整响应通过校验或流解析器在正常 EOF 后最终产出 Completed 终态，
                    // 且当前请求持有对应代次的探测租约时，才执行 CAS 清除护栏
                    if saw_terminal_completed
                        && let (Some(generation), Some(key)) = (probe_generation, guard_key.as_ref())
                    {
                        let _ = refusal_guard
                            .clear_if_generation(
                                &provider_kind,
                                &key.tenant_hash,
                                &key.content_hmac,
                                generation,
                            )
                            .await;
                    }
                };
                let stream = ProviderStream::new(metadata, Box::pin(events), selected.lease);
                let stream = match translator {
                    Some(translator) => stream.with_native_response_translator(translator),
                    None => stream,
                };
                let stream = match count_translator {
                    Some(translator) => stream.with_native_response_translator(translator),
                    None => stream,
                };
                Ok(match stats {
                    Some(stats) => stream.with_filtered_account_feedback(stats, |error| {
                        !crate::transport::is_bare_generic_429(error)
                            && !crate::transport::is_local_guard_refusal(error)
                            && !crate::transport::is_placeholder_only_eof(error)
                    }),
                    None => stream,
                })
            })),
        ).await
    }
}
