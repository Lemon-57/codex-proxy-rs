//! 所有授权共用 RS 原生完成接口，仅在原生保存后核验及修正工作区元数据
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::{
    PluginFault,
    call::host::{AuthSaveRequest, AuthSaveResult},
    client::HostClient,
};
use crate::{
    Job, detail,
    host::{admin, admin_replace_rt, fault},
    recovery, require_idle, settings,
};
use gateway_fleet_kit::POOL_GROUP_NAME;
use serde_json::{Value, json};

fn same_proxy(left: &str, right: &Value) -> bool {
    url::Url::parse(left)
        .ok()
        .zip(right.as_str().and_then(|value| url::Url::parse(value).ok()))
        .is_some_and(|(a, b)| a == b)
}

fn final_status_confirmed(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("normal" | "disabled" | "quota_exhausted" | "rate_limited")
    )
}

#[derive(Clone, Copy)]
struct ResumeFacts {
    team: bool,
    free: bool,
    verified_free: bool,
    in_image_group: bool,
    in_mother_group: bool,
    forced: bool,
    automatic: bool,
    original_enabled: bool,
}

fn resume_enabled(facts: ResumeFacts) -> bool {
    if facts.forced || (facts.automatic && !facts.original_enabled) {
        return false;
    }
    if facts.team {
        return true;
    }
    if facts.free {
        return facts.verified_free
            && facts.in_image_group
            && !facts.in_mother_group
            && facts.original_enabled;
    }
    facts.original_enabled
}

async fn apply_team_schedule(
    host: &HostClient,
    id: &str,
    expected: &Value,
    revision: u64,
) -> Result<Value, PluginFault> {
    let mut wanted = expected.clone();
    let Some((concurrency, weight)) = expected["planType"]
        .as_str()
        .and_then(crate::plans::fixed_team_schedule)
    else {
        return Ok(wanted);
    };
    crate::json::set(&mut wanted, "concurrencyLimit", json!(concurrency));
    crate::json::set(&mut wanted, "weight", json!(weight));
    if wanted == *expected {
        return Ok(wanted);
    }
    let before = detail(host, id).await?;
    if settings(&before) != *expected || before["_credentialRevision"].as_u64() != Some(revision) {
        return Err(fault(
            "Team 调度更新前账号配置或凭据已变化，未修改并发和权重",
        ));
    }
    let reply = admin(
        host,
        "POST",
        "/api/admin/accounts/batch-update",
        Some(json!({"accountIds":[id],"concurrencyLimit":concurrency,"weight":weight})),
    )
    .await
    .map_err(|_| fault("Team 并发和权重更新未确认，请核对实际配置，不会自动重放"))?;
    if reply["accountIds"] != json!([id]) || reply["configRevision"].as_u64().is_none() {
        return Err(fault("Team 并发和权重更新回执不一致，请核对实际配置"));
    }
    let after = detail(host, id).await?;
    if settings(&after) != wanted
        || after["outboundProxyId"] != before["outboundProxyId"]
        || after["_credentialRevision"].as_u64() != Some(revision)
    {
        return Err(fault("Team 并发和权重或固定配置读回不一致，请人工核对"));
    }
    Ok(wanted)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RtReplacementMode {
    Import,
    Mailshop,
}

pub(crate) async fn replace_rt(
    host: &HostClient,
    before: &Value,
    revision: u64,
    rt: &str,
    mode: RtReplacementMode,
) -> Result<bool, PluginFault> {
    let id = before["id"]
        .as_str()
        .ok_or_else(|| fault("原账号 ID 无效"))?;
    let mut expected = settings(before);
    let original_proxy = crate::proxy(host, before).await?;
    let next = revision
        .checked_add(1)
        .ok_or_else(|| fault("原账号凭据版本无效"))?;
    let mut request = json!({"accountId":id,"expectedCredentialRevision":revision,"refreshToken":rt,"allowWorkspaceAndPlanChange":true});
    if mode == RtReplacementMode::Import {
        crate::json::set(&mut request, "allowPlanMismatch", json!(true));
        crate::json::set(&mut request, "allowAnyStatus", json!(true));
    }
    let reply = admin_replace_rt(host, request).await?;
    if reply["accountId"] != id || reply["credentialRevision"].as_u64() != Some(next) {
        return Err(fault("原账号 RT 更新回执不匹配，请人工核对"));
    }
    let saved = if mode == RtReplacementMode::Import {
        Some(recovery::credential(host, id).await?)
    } else {
        None
    };
    let after = detail(host, id).await?;
    let workspace_changed = after["accountId"] != before["accountId"];
    if mode == RtReplacementMode::Mailshop || workspace_changed {
        if after["hasRefreshToken"] != true
            || ["accountId", "planType"]
                .iter()
                .any(|field| after[*field].as_str().is_none_or(str::is_empty))
        {
            return Err(fault("RS 未确认 RT 或新套餐与工作区已保存"));
        }
        crate::json::set(&mut expected, "accountId", after["accountId"].clone());
        crate::json::set(&mut expected, "planType", after["planType"].clone());
    }
    if saved
        .as_ref()
        .is_some_and(|credential| credential.credential_revision != next)
        || after["_credentialRevision"].as_u64() != Some(next)
        || settings(&after) != expected
        || after["outboundProxyId"] != before["outboundProxyId"]
        || !same_proxy(&crate::proxy(host, &after).await?, &json!(original_proxy))
    {
        return Err(fault("原账号 RT、配置或固定代理读回不一致，请人工核对"));
    }
    let apply_schedule = match saved {
        Some(saved) => {
            let plan = recovery::validate_rt_replacement(&recovery::tokens(&saved), &expected)?;
            if workspace_changed
                && !plan
                    .as_deref()
                    .zip(expected["planType"].as_str())
                    .is_some_and(|(verified, stored)| verified.eq_ignore_ascii_case(stored))
            {
                return Err(fault("已保存 RT 的新工作区套餐未确认，请核对原账号"));
            }
            plan.as_deref()
                .and_then(crate::plans::fixed_team_schedule)
                .is_some()
        }
        None => true,
    };
    let free_upgraded =
        mode == RtReplacementMode::Mailshop && crate::grouping::free_upgrade(before, &expected);
    if free_upgraded {
        expected = crate::grouping::assign_mailshop_free_upgrade(host, id, &expected, next)
            .await
            .map_err(|error| fault(&format!("RT 已写回，GPT Pro 归组未确认：{}", error.message)))?;
    }
    // 母号在 ChatGPT Team 分组时归组原样返回，不能报告为已移入 GPT Pro。
    let moved_to_pro = free_upgraded && !crate::grouping::in_mother_group(&expected);
    if apply_schedule {
        expected = apply_team_schedule(host, id, &expected, next)
            .await
            .map_err(|error| fault(&format!("RT 已写回，{}", error.message)))?;
    }
    let final_account = detail(host, id).await?;
    if settings(&final_account) != expected
        || final_account["outboundProxyId"] != before["outboundProxyId"]
        || final_account["_credentialRevision"].as_u64() != Some(next)
        || final_account["_credentialState"] != "ready"
        || (mode == RtReplacementMode::Mailshop
            && (final_account["hasRefreshToken"] != true
                || !final_status_confirmed(&final_account["status"])))
    {
        return Err(fault("RT 更新后的凭据版本、配置或调度状态未确认"));
    }
    Ok(moved_to_pro)
}

fn paid_import_plan(plan: &str) -> bool {
    matches!(
        plan.trim().to_ascii_lowercase().as_str(),
        "team"
            | "business"
            | "self_serve_business_prolite"
            | "plus"
            | "pro"
            | "prolite"
            | "promax"
            | "go"
    )
}

// 接受原生保存所投影的已验证套餐/工作区，其他控制字段仍逐项一致
fn native_settings_match(actual: &Value, expected: &Value, workspace: &str, plan: &str) -> bool {
    let mut actual = settings(actual);
    for (key, verified) in [("accountId", workspace), ("planType", plan)] {
        if actual[key] != expected[key] && actual[key].as_str() != Some(verified) {
            return false;
        }
        crate::json::set(&mut actual, key, expected[key].clone());
    }
    actual == *expected
}

// 仅在显式手动任务中补齐已保存 Team 凭据的元数据，不登录、不交换或恢复旧 RT
pub async fn reconcile_saved_team(host: &HostClient, job: &Job) -> Result<(), PluginFault> {
    if job.automatic {
        return Ok(());
    }
    let before = detail(host, &job.account_id).await?;
    require_idle(&before)?;
    let original = settings(&before);
    let mut saved = recovery::credential(host, &job.account_id).await?;
    let Ok(identity) = recovery::existing_claims(
        recovery::tokens(&saved)["id_token"]
            .as_str()
            .unwrap_or_default(),
    ) else {
        return Ok(());
    };
    let auth = &identity["https://api.openai.com/auth"];
    let workspace = auth["chatgpt_account_id"].as_str().unwrap_or_default();
    let plan = auth["chatgpt_plan_type"].as_str().unwrap_or_default();
    if !crate::plans::team(plan)
        || workspace.is_empty()
        || (original["accountId"] == workspace
            && original["planType"] == plan
            && saved.facts.upstream_account_id.as_deref() == Some(workspace)
            && saved.facts.plan_type.as_deref() == Some(plan))
    {
        return Ok(());
    }
    if before["enabled"] != false {
        return Err(fault("已保存 Team 工作区待核对，请先暂停账号"));
    }
    let subject = recovery::validate_existing_binding(&recovery::tokens(&saved), &original)?;
    if saved
        .facts
        .material
        .get("principal")
        .and_then(|v| v["oauth_subject"].as_str())
        .is_some_and(|v| v != subject)
    {
        return Err(fault("已保存 Team 凭据主体不一致，未修正元数据"));
    }
    let mut target = original.clone();
    crate::json::set(&mut target, "accountId", json!(workspace));
    crate::json::set(&mut target, "planType", json!(plan));
    recovery::validate_existing(
        &json!({"event":"same_workspace","workspaceId":workspace,"originalWorkspaceId":workspace,"tokens":recovery::tokens(&saved)}),
        &target,
    )?;
    let guard = detail(host, &job.account_id).await?;
    require_idle(&guard)?;
    if settings(&guard) != original
        || guard["_credentialRevision"].as_u64() != Some(saved.credential_revision)
    {
        return Err(fault("补齐 Team 元数据前配置或凭据变化，未写入"));
    }
    saved.facts.upstream_account_id = Some(workspace.to_owned());
    saved.facts.plan_type = Some(plan.to_owned());
    saved.facts.material.insert(
        "principal".into(),
        json!({"oauth_subject":subject,"poid":null}),
    );
    let request = AuthSaveRequest::Replace {
        account_id: job.account_id.clone(),
        credential_revision: saved.credential_revision,
        facts: saved.facts.clone(),
    };
    crate::executor::check(host).await?;
    let reply = host
        .call(
            "host.auth.save",
            json!({}),
            serde_json::to_vec(&request).map_err(|_| fault("Team 元数据请求无效"))?,
        )
        .await
        .map_err(|_| fault("Team 元数据保存未确认，请回读，未重放"))?;
    let result: AuthSaveResult =
        serde_json::from_slice(&reply.payload).map_err(|_| fault("Team 元数据回执未确认"))?;
    let read = recovery::credential(host, &job.account_id).await?;
    let after = detail(host, &job.account_id).await?;
    if result.account_id != job.account_id
        || result.credential_revision != saved.credential_revision + 1
        || read.credential_revision != result.credential_revision
        || settings(&after) != target
        || serde_json::to_value(read.facts).map_err(|_| fault("Team 元数据读回失败"))?
            != serde_json::to_value(saved.facts).map_err(|_| fault("Team 元数据读回失败"))?
    {
        return Err(fault("Team 元数据读回未确认，账号保持暂停"));
    }
    Ok(())
}

pub async fn restore(
    host: &HostClient,
    id: &str,
    expected: &Value,
    revision: u64,
    enabled: bool,
) -> Result<(), PluginFault> {
    let before = detail(host, id).await?;
    if settings(&before) != *expected
        || before["_credentialRevision"].as_u64() != Some(revision)
        || require_idle(&before).is_err()
    {
        return Err(fault("恢复调度前账号配置、凭据或在途状态变化，请人工核对"));
    }
    let expected = crate::grouping::assign(host, id, expected, revision).await?;
    let expected = apply_team_schedule(host, id, &expected, revision).await?;
    if enabled {
        admin(
            host,
            "POST",
            "/api/admin/accounts/batch-update",
            Some(json!({"accountIds":[id],"enabled":true})),
        )
        .await
        .map_err(|_| fault("恢复调度结果不确定，请核对实际启停状态，不会自动重放"))?;
    }
    let after = detail(host, id).await?;
    let mut target = expected.clone();
    crate::json::set(&mut target, "enabled", json!(enabled));
    if settings(&after) != target
        || after["_credentialRevision"].as_u64() != Some(revision)
        || !final_status_confirmed(&after["status"])
    {
        return Err(fault("最终授权配置或调度状态未确认，请人工核对"));
    }
    Ok(())
}

pub async fn complete(
    host: &HostClient,
    job: &Job,
    snapshot: &mut Value,
    output: &Value,
) -> Result<(String, bool), PluginFault> {
    if snapshot["newAccount"] == true {
        return complete_new_account(host, job, snapshot, output).await;
    }
    let event = output["event"].as_str().unwrap_or_default();
    let forced = event == "forced_workspace";
    let free = matches!(event, "free_fallback" | "forced_free");
    let team = event == "team_upgrade";
    let recovered = event == "workspace_recovered";
    let accept_current_profile = event == "complete" && snapshot["acceptCurrentProfile"] == true;
    if !matches!(
        event,
        "complete"
            | "free_fallback"
            | "forced_free"
            | "forced_workspace"
            | "team_upgrade"
            | "workspace_recovered"
    ) || output.get("tokens").is_some()
        || (forced
            && (job.force_workspace_id.as_deref() != output["workspaceId"].as_str()
                || output["administratorConfirmed"] != true))
        || (!forced && job.force_workspace_id.is_some())
        || (event == "forced_free"
            && (!job.free_fallback || output["administratorConfirmed"] != true))
        || (team
            && (output["uniqueTeamConfirmed"] != true
                || !snapshot["settings"]["planType"]
                    .as_str()
                    .is_some_and(|p| p.trim().eq_ignore_ascii_case("free"))))
        || (recovered
            && (snapshot["recoverWorkspace"] != true
                || !recovery::missing_workspace(&snapshot["settings"])
                || output["uniqueWorkspaceConfirmed"] != true
                || !matches!(output["selectedPlan"].as_str(), Some("free" | "team"))))
    {
        return Err(fault(
            "授权类型与原账号或管理员确认不一致，未提交原生完成接口",
        ));
    }
    let original = snapshot["settings"].clone();
    if ["email", "userId", "planType"]
        .iter()
        .any(|key| original[*key].as_str().is_none_or(|v| v.trim().is_empty()))
        || (!recovered
            && original["accountId"]
                .as_str()
                .is_none_or(|v| v.trim().is_empty()))
    {
        return Err(fault("原账号身份、工作区或套餐不完整，未提交原生完成接口"));
    }
    let current = detail(host, &job.account_id).await?;
    require_idle(&current)?;
    if settings(&current) != original
        || current["_credentialRevision"] != snapshot["credentialRevision"]
    {
        return Err(fault("登录期间账号配置或凭据变化，未提交原生完成接口"));
    }
    let old = recovery::credential(host, &job.account_id).await?;
    if Some(old.credential_revision) != snapshot["credentialRevision"].as_u64()
        || old.facts.upstream_user_id.as_deref() != original["userId"].as_str()
    {
        return Err(fault("原账号身份或凭据版本未确认，未提交原生完成接口"));
    }
    let old_subject = if recovered {
        recovery::validate_existing_binding(&recovery::tokens(&old), &original)?
    } else if team || accept_current_profile {
        recovery::subject_for_profile_change(&old)?
    } else {
        recovery::subject(&old)?
    };
    let callback = output["callbackUrl"]
        .as_str()
        .ok_or_else(|| fault("授权码回调缺失，未提交原生完成接口"))?;
    if original["enabled"] == true {
        admin(
            host,
            "POST",
            "/api/admin/accounts/batch-update",
            Some(json!({"accountIds":[job.account_id],"enabled":false})),
        )
        .await
        .map_err(|_| fault("原生授权前暂停结果不确定，请核对账号状态"))?;
    }
    let mut expected = original.clone();
    crate::json::set(&mut expected, "enabled", json!(false));
    let paused = detail(host, &job.account_id).await?;
    require_idle(&paused)?;
    if settings(&paused) != expected
        || paused["_credentialRevision"] != snapshot["credentialRevision"]
    {
        return Err(fault(
            "暂停后账号配置、凭据或在途状态变化，未提交原生完成接口",
        ));
    }
    let mut completion =
        json!({"provider":"openai","flowId":snapshot["flowId"],"callbackUrl":callback});
    if accept_current_profile {
        crate::json::set(
            &mut completion,
            "expectedIdentityRevision",
            json!(old.credential_revision),
        );
    }
    let done = admin(
        host,
        "POST",
        "/api/admin/accounts/oauth/complete",
        Some(completion),
    )
    .await
    .map_err(|error| {
        fault(&format!(
            "RS 原生 OAuth 完成接口未确认：{}；账号保持暂停，请先核对提交回执",
            error.message
        ))
    })?;
    if done["accountId"] != job.account_id {
        return Err(fault("原生 OAuth 返回账号不一致，账号保持暂停"));
    }
    let after = detail(host, &job.account_id).await?;
    let mut saved = recovery::credential(host, &job.account_id).await?;
    if after["_credentialRevision"].as_u64() != Some(old.credential_revision + 1)
        || saved.credential_revision != old.credential_revision + 1
    {
        return Err(fault(
            "原生 OAuth 保存后的配置或精确凭据版本未确认，账号保持暂停",
        ));
    }
    let tokens = recovery::tokens(&saved);
    let identity = recovery::claims(
        tokens["id_token"]
            .as_str()
            .ok_or_else(|| fault("原生保存的 ID Token 缺失"))?,
    )?;
    let actual = identity["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .ok_or_else(|| fault("原生授权工作区缺失"))?;
    let selected = output["workspaceId"].as_str().filter(|s| !s.is_empty());
    if (event == "complete"
        && !accept_current_profile
        && Some(actual) != original["accountId"].as_str())
        || selected.is_some_and(|s| s != actual)
        || Some(old_subject.as_str()) != identity["sub"].as_str()
    {
        return Err(fault("原生保存的授权主体或工作区不一致，账号保持暂停"));
    }
    let mut token_binding = original.clone();
    if accept_current_profile {
        crate::json::set(&mut token_binding, "accountId", json!(actual));
        crate::json::set(
            &mut token_binding,
            "planType",
            identity["https://api.openai.com/auth"]["chatgpt_plan_type"].clone(),
        );
    }
    let mut checked = output.clone();
    crate::json::set(
        &mut checked,
        "event",
        json!(if event == "complete" {
            "same_workspace"
        } else {
            event
        }),
    );
    crate::json::set(&mut checked, "workspaceId", json!(actual));
    crate::json::set(
        &mut checked,
        "originalWorkspaceId",
        token_binding["accountId"].clone(),
    );
    crate::json::set(&mut checked, "tokens", tokens);
    let (identity, _) = recovery::validate(&checked, &token_binding)?;
    let plan = identity["https://api.openai.com/auth"]["chatgpt_plan_type"]
        .as_str()
        .ok_or_else(|| fault("原生授权套餐缺失"))?
        .trim()
        .to_ascii_lowercase();
    if !native_settings_match(&after, &expected, actual, &plan) {
        return Err(fault("原生保存后账号控制配置变化，账号保持暂停"));
    }
    if event != "complete" {
        let guard = detail(host, &job.account_id).await?;
        require_idle(&guard)?;
        if !native_settings_match(&guard, &expected, actual, &plan)
            || guard["_credentialRevision"].as_u64() != Some(saved.credential_revision)
        {
            return Err(fault("工作区元数据写回前配置或凭据变化，账号保持暂停"));
        }
        // 原生已交换并保存 RT，此处仅修正工作区元数据，令牌材料逐字段保持原样
        let native_material = saved.facts.material.clone();
        saved.facts.upstream_account_id = Some(actual.to_owned());
        saved.facts.plan_type = Some(plan.clone());
        saved.facts.material.insert(
            "principal".into(),
            json!({"oauth_subject":identity["sub"],"poid":null}),
        );
        for key in ["access_token", "refresh_token", "id_token"] {
            if saved.facts.material.get(key) != native_material.get(key) {
                return Err(fault("工作区元数据变更不得替换原生令牌"));
            }
        }
        let request = AuthSaveRequest::Replace {
            account_id: job.account_id.clone(),
            credential_revision: saved.credential_revision,
            facts: saved.facts.clone(),
        };
        crate::executor::check(host).await?;
        let reply = host
            .call(
                "host.auth.save",
                json!({}),
                serde_json::to_vec(&request).map_err(|_| fault("工作区元数据请求无效"))?,
            )
            .await
            .map_err(|_| fault("工作区元数据保存结果不确定，账号保持暂停"))?;
        let result: AuthSaveResult = serde_json::from_slice(&reply.payload)
            .map_err(|_| fault("工作区元数据保存结果未确认"))?;
        if result.account_id != job.account_id
            || result.credential_revision != saved.credential_revision + 1
        {
            return Err(fault("工作区元数据凭据版本未确认"));
        }
        saved.credential_revision = result.credential_revision;
        crate::json::set(&mut expected, "accountId", json!(actual));
        crate::json::set(&mut expected, "planType", json!(plan));
        let read = recovery::credential(host, &job.account_id).await?;
        if read.credential_revision != saved.credential_revision
            || serde_json::to_value(read.facts).map_err(|_| fault("元数据校验失败"))?
                != serde_json::to_value(&saved.facts).map_err(|_| fault("元数据校验失败"))?
        {
            return Err(fault("工作区元数据完整读回失败"));
        }
    }
    let verified = detail(host, &job.account_id).await?;
    if event == "complete" {
        crate::json::set(&mut expected, "accountId", json!(actual));
        crate::json::set(&mut expected, "planType", json!(plan));
    }
    if settings(&verified) != expected
        || verified["_credentialRevision"].as_u64() != Some(saved.credential_revision)
    {
        return Err(fault("原生授权最终状态未确认，账号保持暂停"));
    }
    let free_upgraded = crate::grouping::free_upgrade(&original, &expected);
    let expected = if free_upgraded {
        let grouped = crate::grouping::assign_free_upgrade(
            host,
            &job.account_id,
            &expected,
            saved.credential_revision,
        )
        .await?;
        if grouped["planType"].as_str().is_some_and(|plan| {
            plan.trim()
                .eq_ignore_ascii_case(crate::plans::BUSINESS_PROLITE)
        }) {
            crate::grouping::assign(host, &job.account_id, &grouped, saved.credential_revision)
                .await?
        } else {
            grouped
        }
    } else {
        require_idle(&verified)?;
        crate::grouping::assign(host, &job.account_id, &expected, saved.credential_revision).await?
    };
    let expected = if job.import_info.is_some() {
        crate::import_profile::apply_details(
            host,
            &Value::Null,
            &job.account_id,
            &expected,
            saved.credential_revision,
            job.started_at
                .ok_or_else(|| fault("导入开始时间缺失，账号保持暂停"))?,
        )
        .await?
    } else {
        expected
    };
    let recovered_team = recovered && crate::grouping::team(&expected);
    let free = free || (recovered && !recovered_team);
    let verified_free = expected["planType"]
        .as_str()
        .is_some_and(|plan| plan.trim().eq_ignore_ascii_case("free"));
    let resume = resume_enabled(ResumeFacts {
        team: team || recovered_team,
        free,
        verified_free,
        in_image_group: crate::grouping::in_pool_group(&expected),
        in_mother_group: crate::grouping::in_mother_group(&original)
            || crate::grouping::in_mother_group(&expected),
        forced,
        automatic: job.automatic,
        original_enabled: original["enabled"] == true,
    });
    crate::json::set(snapshot, "postAuthorizationSettings", expected.clone());
    crate::json::set(snapshot, "resumeEnabled", json!(resume));
    crate::json::set(
        snapshot,
        "authorizedCredentialRevision",
        json!(saved.credential_revision),
    );
    let base_message = if recovered_team {
        "RS 原生 OAuth 已补齐并验证唯一 Team 工作区"
    } else if team {
        "原生授权已切换到唯一 Team 工作区"
    } else if free {
        "原生授权已退回同一用户 Free"
    } else if forced {
        "管理员已确认，原生工作区授权已保存，已停止调度"
    } else if accept_current_profile
        && (expected["accountId"] != original["accountId"]
            || expected["planType"] != original["planType"])
    {
        "RS 原生 OAuth 已写回同一账号的 RT，套餐及工作区按新凭据确认"
    } else {
        "RS 原生 OAuth 已换取、保存 RT，身份及配置已读回确认"
    };
    let mother_group = crate::grouping::in_mother_group(&original);
    let message = if mother_group && (free_upgraded || crate::grouping::team(&expected)) {
        format!("{base_message}；保留 ChatGPT Team 分组")
    } else if free_upgraded || crate::grouping::team(&expected) {
        format!("{base_message}；已移入 GPT Pro 分组")
    } else if !mother_group
        && verified_free
        && original["groups"]
            .as_array()
            .is_some_and(|groups| groups.iter().any(|g| g["name"] == "GPT Pro"))
    {
        format!("{base_message}；已移入 {POOL_GROUP_NAME} 分组")
    } else {
        base_message.into()
    };
    let message = if free {
        if resume {
            format!("{message}；已按原状态恢复调度")
        } else if original["enabled"] == true {
            format!("{message}；已停止调度")
        } else {
            format!("{message}；保持停用")
        }
    } else {
        message
    };
    Ok((message, free))
}

fn new_account_workspace_matches(output: &Value, account: &Value) -> bool {
    account["accountId"]
        .as_str()
        .filter(|workspace| !workspace.is_empty())
        .is_some_and(|workspace| {
            output
                .get("workspaceId")
                .is_none_or(|selected| selected.as_str() == Some(workspace))
        })
}

async fn complete_new_account(
    host: &HostClient,
    job: &Job,
    snapshot: &mut Value,
    output: &Value,
) -> Result<(String, bool), PluginFault> {
    if output["event"] != "complete" || output.get("tokens").is_some() {
        return Err(fault("新增账号必须取得 RS 原生授权回调，未提交完成接口"));
    }
    let callback = output["callbackUrl"]
        .as_str()
        .ok_or_else(|| fault("新增账号授权码回调缺失，未提交原生完成接口"))?;
    let flow = snapshot["flowId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| fault("新增账号 OAuth flow 缺失"))?;
    let settings = snapshot["settings"].clone();
    let body = json!({
        "provider":"openai",
        "flowId":flow,
        "callbackUrl":callback,
        "settings":settings,
        "leaseId":snapshot["leaseId"],
    });
    // 新号必须经原生通道完成：它负责把账号绑定到预留的固定出口，没有直连 RS 的旁路。
    let done = crate::onboarding::request(
        host,
        &snapshot["protectedTransport"],
        "/api/admin/accounts/oauth/complete",
        body,
    )
    .await?;
    let id = done["accountId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| fault("RS 新增 OAuth 未返回账号 ID"))?;
    crate::json::set(snapshot, "createdAccountId", json!(id));
    if job.import_info.is_some() {
        crate::onboarding::record_saved_account(host, &job.request_id, id).await?;
    }
    let account = detail(host, id).await?;
    if account["provider"] != "openai"
        || account["authenticationKind"] != "oauth"
        || account["enabled"] != false
        || account["email"].as_str().is_none_or(|email| {
            !email.eq_ignore_ascii_case(snapshot["email"].as_str().unwrap_or_default())
        })
        || account["planType"].as_str().is_none_or(|plan| {
            !(paid_import_plan(plan)
                || (snapshot["allowFreeNew"] == true && plan.trim().eq_ignore_ascii_case("free")))
        })
        || require_idle(&account).is_err()
    {
        return Err(fault("新增账号身份、套餐或停用状态读回不一致"));
    }
    let expected_groups = settings["groupIds"].as_array().cloned().unwrap_or_default();
    let actual_groups = account["groups"]
        .as_array()
        .ok_or_else(|| fault("新增账号分组读回格式无效"))?;
    let mut actual_ids = actual_groups
        .iter()
        .filter_map(|group| group["id"].as_str())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut expected_ids = expected_groups
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    actual_ids.sort_unstable();
    expected_ids.sort_unstable();
    if actual_ids != expected_ids || account["notes"] != settings["notes"] {
        return Err(fault("新增账号分组或三字段备注读回不一致"));
    }
    let credential = recovery::credential(host, id).await?;
    let tokens = recovery::tokens(&credential);
    let check = json!({"event":"same_workspace","workspaceId":account["accountId"],
        "originalWorkspaceId":account["accountId"],"tokens":tokens});
    recovery::validate(&check, &crate::settings(&account))?;
    if credential.credential_revision != account["_credentialRevision"].as_u64().unwrap_or(0)
        || !new_account_workspace_matches(output, &account)
        || !same_proxy(&crate::proxy(host, &account).await?, &snapshot["proxy"])
    {
        return Err(fault("新增账号凭据版本、所选工作区或固定代理不一致"));
    }
    let verified_settings = crate::grouping::assign(
        host,
        id,
        &crate::settings(&account),
        credential.credential_revision,
    )
    .await?;
    let verified_settings = crate::import_profile::apply(
        host,
        &snapshot["protectedTransport"],
        id,
        &verified_settings,
        credential.credential_revision,
        snapshot["importStartedAt"]
            .as_u64()
            .ok_or_else(|| fault("导入开始时间缺失，账号保持暂停"))?,
    )
    .await?;
    crate::json::set(snapshot, "postAuthorizationSettings", verified_settings);
    let paid = account["planType"].as_str().is_some_and(paid_import_plan);
    let grouped_free = !paid
        && (crate::import_profile::free_default_profile(&snapshot["postAuthorizationSettings"])
            .is_some()
            || snapshot["postAuthorizationSettings"]["groups"]
                .as_array()
                .is_some_and(|groups| !groups.is_empty()));
    crate::json::set(snapshot, "resumeEnabled", json!(paid || grouped_free));
    crate::json::set(
        snapshot,
        "authorizedCredentialRevision",
        json!(credential.credential_revision),
    );
    Ok((
        if paid {
            "RS 原生 OAuth 已创建并保存付费账号 RT，备注与分组已读回确认".into()
        } else if grouped_free {
            "RS 原生 OAuth 已创建并保存 Free RT，默认分组已读回确认".into()
        } else {
            "RS 原生 OAuth 已保存 Free RT，未发现唯一 Team 成员资格，账号保持暂停".into()
        },
        false,
    ))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::{ResumeFacts, final_status_confirmed, resume_enabled};
    use serde_json::json;

    fn resume_facts() -> ResumeFacts {
        ResumeFacts {
            team: false,
            free: false,
            verified_free: false,
            in_image_group: false,
            in_mother_group: false,
            forced: false,
            automatic: false,
            original_enabled: false,
        }
    }

    #[test]
    fn new_account_accepts_an_implicit_workspace_but_checks_an_explicit_selection() {
        let account = json!({"accountId":"issued-workspace"});
        for output in [json!({}), json!({"workspaceId":"issued-workspace"})] {
            assert!(super::new_account_workspace_matches(&output, &account));
        }
        for workspace in [json!(""), json!(null), json!("other-workspace")] {
            assert!(!super::new_account_workspace_matches(
                &json!({"workspaceId":workspace}),
                &account
            ));
        }
        assert!(!super::new_account_workspace_matches(
            &json!({}),
            &json!({})
        ));
    }

    #[test]
    fn paid_import_accepts_pro_variants_without_accepting_unknown_plans() {
        for plan in [
            "team",
            "business",
            "self_serve_business_prolite",
            "plus",
            "pro",
            "prolite",
            "promax",
            "go",
            " ProLite ",
        ] {
            assert!(super::paid_import_plan(plan));
        }
        for plan in ["free", "", "unknown", "professional"] {
            assert!(!super::paid_import_plan(plan));
        }
    }

    #[test]
    fn proxy_normalization_preserves_authentication_and_fixed_endpoint() {
        assert!(super::same_proxy(
            "http://fixture:pass@127.0.0.1:21001/",
            &json!("http://fixture:pass@127.0.0.1:21001")
        ));
        assert!(!super::same_proxy(
            "http://fixture:other@127.0.0.1:21001/",
            &json!("http://fixture:pass@127.0.0.1:21001")
        ));
        assert!(!super::same_proxy(
            "http://fixture:pass@127.0.0.1:21002/",
            &json!("http://fixture:pass@127.0.0.1:21001")
        ));
    }

    #[test]
    fn final_status_accepts_stable_rs_account_states() {
        for status in ["normal", "disabled", "quota_exhausted", "rate_limited"] {
            assert!(final_status_confirmed(&json!(status)));
        }
    }

    #[test]
    fn final_status_rejects_unconfirmed_or_error_states() {
        for status in ["error", "unknown", ""] {
            assert!(!final_status_confirmed(&json!(status)));
        }
        assert!(!final_status_confirmed(&json!(null)));
    }

    #[test]
    fn free_in_image_restores_original_enabled_state() {
        for automatic in [false, true] {
            for originally_enabled in [false, true] {
                for original_paid in [false, true] {
                    let expected = originally_enabled;
                    assert_eq!(
                        resume_enabled(ResumeFacts {
                            free: true,
                            verified_free: true,
                            in_image_group: true,
                            automatic,
                            original_enabled: originally_enabled,
                            ..resume_facts()
                        },),
                        expected,
                        "automatic={automatic}, original_enabled={originally_enabled}, became_free={original_paid}"
                    );
                }
            }
        }
    }

    #[test]
    fn free_outside_image_or_in_mother_group_keeps_existing_stop_behavior() {
        for (in_image_group, in_mother_group) in [(false, false), (true, true), (false, true)] {
            for automatic in [false, true] {
                for originally_enabled in [false, true] {
                    for became_free in [false, true] {
                        assert!(
                            !resume_enabled(ResumeFacts {
                                free: true,
                                verified_free: true,
                                in_image_group,
                                in_mother_group,
                                automatic,
                                original_enabled: originally_enabled,
                                ..resume_facts()
                            },),
                            "in_image={in_image_group}, in_mother={in_mother_group}, automatic={automatic}, original_enabled={originally_enabled}, became_free={became_free}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn free_restore_requires_a_verified_free_plan() {
        for verified_free in [false, true] {
            for originally_enabled in [false, true] {
                assert_eq!(
                    resume_enabled(ResumeFacts {
                        free: true,
                        verified_free,
                        in_image_group: true,
                        original_enabled: originally_enabled,
                        ..resume_facts()
                    },),
                    verified_free && originally_enabled
                );
            }
        }
    }

    #[test]
    fn forced_workspace_never_restores_scheduling() {
        for team in [false, true] {
            for free in [false, true] {
                for verified_free in [false, true] {
                    for in_image_group in [false, true] {
                        for in_mother_group in [false, true] {
                            for automatic in [false, true] {
                                for originally_enabled in [false, true] {
                                    assert!(!resume_enabled(ResumeFacts {
                                        team,
                                        free,
                                        verified_free,
                                        in_image_group,
                                        in_mother_group,
                                        forced: true,
                                        automatic,
                                        original_enabled: originally_enabled,
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn team_branch_preserves_manual_resume_and_automatic_protection() {
        for automatic in [false, true] {
            for originally_enabled in [false, true] {
                for free in [false, true] {
                    assert_eq!(
                        resume_enabled(ResumeFacts {
                            team: true,
                            free,
                            verified_free: free,
                            in_image_group: true,
                            automatic,
                            original_enabled: originally_enabled,
                            ..resume_facts()
                        },),
                        !automatic || originally_enabled,
                        "automatic={automatic}, original_enabled={originally_enabled}, free={free}"
                    );
                }
            }
        }
    }

    #[test]
    fn non_free_branch_restores_only_originally_enabled_accounts() {
        for automatic in [false, true] {
            for originally_enabled in [false, true] {
                assert_eq!(
                    resume_enabled(ResumeFacts {
                        automatic,
                        original_enabled: originally_enabled,
                        ..resume_facts()
                    },),
                    originally_enabled,
                    "automatic={automatic}, original_enabled={originally_enabled}"
                );
            }
        }
    }

    #[test]
    fn normal_completion_outside_image_keeps_existing_behavior() {
        for automatic in [false, true] {
            for originally_enabled in [false, true] {
                assert_eq!(
                    resume_enabled(ResumeFacts {
                        verified_free: true,
                        automatic,
                        original_enabled: originally_enabled,
                        ..resume_facts()
                    },),
                    originally_enabled,
                    "automatic={automatic}, original_enabled={originally_enabled}"
                );
            }
        }
    }
}
