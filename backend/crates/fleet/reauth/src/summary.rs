//! 独立持久化最近批次汇总与逐账号最新授权结果，避免队列 256 KiB 裁剪或页面刷新丢失计数
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]

use crate::sdk::{
    PluginFault,
    call::host::{StateGetResult, StatePutResult},
    client::HostClient,
};
use crate::{
    Queue, diagnostics,
    host::{fault, now},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const STATE_KEY: &str = "summary";
const STATE_LIMIT: usize = 240 * 1024;
const MAX_MESSAGE_CHARS: usize = 240;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountOutcome {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub batch_id: String,
    pub status: String,
    pub step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub at: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub automatic: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchState {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<u64>,
    pub total: usize,
    #[serde(default)]
    pub results: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchState>,
    #[serde(default)]
    pub outcomes: BTreeMap<String, AccountOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchSummary {
    pub request_id: String,
    pub submitted_at: Option<u64>,
    pub total: usize,
    pub queued: usize,
    pub running: usize,
    pub success: usize,
    pub failed: usize,
    pub review: usize,
    pub interrupted: usize,
    pub cancelled: usize,
    pub results: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_summary: Option<BatchSummary>,
    pub latest_outcomes: BTreeMap<String, AccountOutcome>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn status_code(status: &str) -> Option<&'static str> {
    match status {
        "success" => Some("s"),
        "failed" => Some("f"),
        "review" => Some("r"),
        "interrupted" => Some("i"),
        "cancelled" => Some("c"),
        _ => None,
    }
}

fn code_to_status(code: &str) -> &'static str {
    match code {
        "s" => "success",
        "f" => "failed",
        "r" => "review",
        "i" => "interrupted",
        "c" => "cancelled",
        _ => "failed",
    }
}

fn batch_id_of(request_id: &str) -> &str {
    request_id
        .split_once(':')
        .map(|(prefix, _)| prefix)
        .unwrap_or(request_id)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let clipped: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

pub async fn load(host: &HostClient) -> Result<(SummaryState, Option<u64>), PluginFault> {
    let reply = host
        .call(
            "host.state.get",
            json!({"namespace":"reauth-manager","key":STATE_KEY}),
            vec![],
        )
        .await
        .map_err(|e| e.into_plugin_fault())?;
    let data: StateGetResult =
        serde_json::from_value(reply.result).map_err(|_| fault("批次统计状态读取失败"))?;
    match data.record {
        Some(record) => Ok((
            serde_json::from_value(record.value).unwrap_or_default(),
            Some(record.version),
        )),
        None => Ok((SummaryState::default(), None)),
    }
}

fn compact_state(state: &SummaryState, limit: usize) -> Result<Value, PluginFault> {
    let mut working = state.clone();
    let mut size = serde_json::to_vec(&working)
        .map_err(|_| fault("批次统计编码失败"))?
        .len();
    if size <= limit {
        return serde_json::to_value(&working).map_err(|_| fault("批次统计编码失败"));
    }
    for outcome in working.outcomes.values_mut() {
        if !outcome.message.is_empty() {
            outcome.message = truncate_chars(&outcome.message, 96);
        }
    }
    size = serde_json::to_vec(&working)
        .map_err(|_| fault("批次统计编码失败"))?
        .len();
    if size > limit && !working.outcomes.is_empty() {
        let active_batch = working
            .batch
            .as_ref()
            .map(|batch| batch.request_id.as_str())
            .unwrap_or_default()
            .to_owned();
        let mut order: Vec<(bool, bool, u64, String)> = working
            .outcomes
            .iter()
            .map(|(id, item)| {
                let in_current = !active_batch.is_empty() && item.batch_id == active_batch;
                let important = item.status == "failed" || item.status == "review";
                (in_current, important, item.at, id.clone())
            })
            .collect();
        order.sort();
        for (_, _, _, id) in order {
            if size <= limit {
                size = serde_json::to_vec(&working)
                    .map_err(|_| fault("批次统计编码失败"))?
                    .len();
                if size <= limit {
                    break;
                }
            }
            if let Some(removed) = working.outcomes.remove(&id) {
                let entry_len = serde_json::to_vec(&removed)
                    .map_err(|_| fault("批次统计编码失败"))?
                    .len()
                    + id.len()
                    + 3;
                size = size.saturating_sub(entry_len);
            }
        }
        size = serde_json::to_vec(&working)
            .map_err(|_| fault("批次统计编码失败"))?
            .len();
    }
    if size > limit
        && let Some(batch) = &mut working.batch
    {
        batch.results.clear();
    }
    serde_json::to_value(&working).map_err(|_| fault("批次统计编码失败"))
}

async fn save(
    host: &HostClient,
    state: &SummaryState,
    version: Option<u64>,
) -> Result<(), PluginFault> {
    crate::executor::check(host).await?;
    let value = compact_state(state, STATE_LIMIT)?;
    let reply = host
        .call(
            "host.state.put",
            json!({"namespace":"reauth-manager","key":STATE_KEY,"value":value,"expected_version":version}),
            vec![],
        )
        .await
        .map_err(|e| e.into_plugin_fault())?;
    let _: StatePutResult =
        serde_json::from_value(reply.result).map_err(|_| fault("批次统计保存失败"))?;
    Ok(())
}

fn discover_batch_id(queue: &Queue) -> Option<String> {
    if let Some(id) = queue.first_pending_batch_id() {
        return Some(id.to_owned());
    }
    queue
        .jobs_slice()
        .iter()
        .rev()
        .find(|job| {
            !job.account_id.is_empty()
                && !job.automatic
                && job.import_info.is_none()
                && job.request_id.contains(':')
        })
        .map(|job| batch_id_of(&job.request_id).to_owned())
}

pub fn merge_queue(
    state: &mut SummaryState,
    queue: &Queue,
    new_batch: Option<(&str, usize)>,
    deleted_ids: Option<&[String]>,
) {
    if let Some(ids) = deleted_ids {
        let removed: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
        state
            .outcomes
            .retain(|id, _| !removed.contains(id.as_str()));
        if let Some(batch) = &mut state.batch {
            let before = batch.results.len();
            batch.results.retain(|id, _| !removed.contains(id.as_str()));
            let dropped = before.saturating_sub(batch.results.len());
            batch.total = batch.total.saturating_sub(dropped);
        }
    }
    if let Some((request_id, count)) = new_batch {
        if state
            .batch
            .as_ref()
            .is_none_or(|existing| existing.request_id != request_id)
        {
            state.batch = Some(BatchState {
                request_id: request_id.to_owned(),
                submitted_at: Some(now()),
                total: count,
                results: BTreeMap::new(),
            });
        }
    } else if state.batch.is_none()
        && let Some(discovered) = discover_batch_id(queue)
    {
        let earliest = queue
            .jobs_slice()
            .iter()
            .filter(|job| batch_id_of(&job.request_id) == discovered)
            .filter_map(|job| job.started_at.or(job.finished_at))
            .min();
        state.batch = Some(BatchState {
            request_id: discovered,
            submitted_at: earliest,
            total: 0,
            results: BTreeMap::new(),
        });
    }

    let mut finished_jobs: Vec<_> = queue
        .jobs_slice()
        .iter()
        .filter(|job| !job.account_id.is_empty() && !job.active())
        .collect();
    finished_jobs.sort_by_key(|job| job.finished_at.unwrap_or(0));

    for job in finished_jobs {
        let Some(code) = status_code(&job.status) else {
            continue;
        };
        let job_batch = batch_id_of(&job.request_id);
        if let Some(batch) = &mut state.batch
            && batch.request_id == job_batch
            && job.import_info.is_none()
        {
            batch
                .results
                .insert(job.account_id.clone(), code.to_owned());
        }

        let at = job.finished_at.or(job.started_at).unwrap_or(0);
        // 尚未开始就被取消的排队项，不记入账号上次真实授权结果（批次结果仍保留 c）
        if job.status == "cancelled" && job.started_at.is_none() {
            continue;
        }
        let should_update = state.outcomes.get(&job.account_id).is_none_or(|previous| {
            at > previous.at || (at == previous.at && job.request_id != previous.request_id)
        });
        if should_update {
            let category = if job.status == "failed" {
                Some(diagnostics::login_failure_category(&job.message).to_owned())
            } else {
                None
            };
            let message = if job.status == "success" {
                String::new()
            } else {
                truncate_chars(&job.message, MAX_MESSAGE_CHARS)
            };
            state.outcomes.insert(
                job.account_id.clone(),
                AccountOutcome {
                    request_id: job.request_id.clone(),
                    batch_id: job_batch.to_owned(),
                    status: job.status.clone(),
                    step: job.step.clone(),
                    category,
                    at,
                    automatic: job.automatic,
                    message,
                },
            );
        }
    }

    if let Some(batch) = &mut state.batch {
        let (queued, running) = queue.count_batch_active(&batch.request_id);
        let observed = queued + running + batch.results.len();
        if observed > batch.total {
            batch.total = observed;
        }
    }
}

fn view_from_merged(merged: SummaryState, queue: &Queue) -> SummaryView {
    let batch_summary = merged.batch.map(|batch| {
        let (queued, running) = queue.count_batch_active(&batch.request_id);
        let mut success = 0usize;
        let mut failed = 0usize;
        let mut review = 0usize;
        let mut interrupted = 0usize;
        let mut cancelled = 0usize;
        let mut results = BTreeMap::new();
        for (account_id, code) in &batch.results {
            let status = code_to_status(code);
            match status {
                "success" => success += 1,
                "failed" => failed += 1,
                "review" => review += 1,
                "interrupted" => interrupted += 1,
                "cancelled" => cancelled += 1,
                _ => {}
            }
            results.insert(account_id.clone(), status.to_owned());
        }
        let total = batch
            .total
            .max(queued + running + success + failed + review + interrupted + cancelled);
        BatchSummary {
            request_id: batch.request_id,
            submitted_at: batch.submitted_at,
            total,
            queued,
            running,
            success,
            failed,
            review,
            interrupted,
            cancelled,
            results,
        }
    });
    SummaryView {
        batch_summary,
        latest_outcomes: merged.outcomes,
    }
}

pub fn build_view(state: &SummaryState, queue: &Queue) -> SummaryView {
    let mut merged = state.clone();
    merge_queue(&mut merged, queue, None, None);
    view_from_merged(merged, queue)
}

pub async fn sync_from_queue(
    host: &HostClient,
    queue: &Queue,
    new_batch: Option<(&str, usize)>,
    deleted_ids: Option<&[String]>,
) -> Result<SummaryView, PluginFault> {
    let (mut state, version) = load(host).await?;
    let before = state.clone();
    merge_queue(&mut state, queue, new_batch, deleted_ids);
    if state != before || version.is_none() && (state.batch.is_some() || !state.outcomes.is_empty())
    {
        save(host, &state, version).await?;
    }
    Ok(view_from_merged(state, queue))
}

pub async fn read_view(host: &HostClient, queue: &Queue) -> Result<SummaryView, PluginFault> {
    let (mut state, _) = load(host).await?;
    merge_queue(&mut state, queue, None, None);
    Ok(view_from_merged(state, queue))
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
    use crate::Job;

    #[test]
    fn batch_counts_survive_job_history_trimming_and_later_success_clears_failure() {
        let mut state = SummaryState::default();
        let mut queue = Queue::default();
        let batch = "403b990e-a39d-4cdd-a6d8-4792dbbdc903";
        merge_queue(&mut state, &queue, Some((batch, 3)), None);

        let mut email_fail = Job::queued(batch, "acct_1".into());
        email_fail.started_at = Some(10);
        email_fail.finish(
            "failed",
            "邮箱验证码验证：上游要求邮箱验证码，当前任务不支持人工补码续跑（HTTP 200）",
        );
        email_fail.finished_at = Some(20);

        let mut ok_job = Job::queued(batch, "acct_2".into());
        ok_job.started_at = Some(21);
        ok_job.finish("success", "RS 原生 OAuth 已换取、保存 RT");
        ok_job.finished_at = Some(30);

        let running_job = Job {
            status: "running".into(),
            step: "login".into(),
            started_at: Some(31),
            ..Job::queued(batch, "acct_3".into())
        };
        queue.push_test_jobs(vec![email_fail, ok_job, running_job]);
        merge_queue(&mut state, &queue, None, None);

        // 即使旧 job 从 queue.jobs 被裁剪掉，汇总计数与账号最新结果仍完整保留
        queue.retain_active_only_for_test();
        let view = build_view(&state, &queue);
        let batch_view = view.batch_summary.as_ref().unwrap();
        assert_eq!(batch_view.total, 3);
        assert_eq!(batch_view.running, 1);
        assert_eq!(batch_view.success, 1);
        assert_eq!(batch_view.failed, 1);
        assert_eq!(
            view.latest_outcomes["acct_1"].category.as_deref(),
            Some("email_verification")
        );
        assert_eq!(view.latest_outcomes["acct_2"].status, "success");
        assert_eq!(view.latest_outcomes["acct_2"].message, "");

        // 后续手动重新授权成功，必须覆盖 acct_1 的邮箱验证失败
        let mut recovered = Job::queued("11111111-1111-4111-8111-111111111111", "acct_1".into());
        recovered.started_at = Some(40);
        recovered.finish("success", "已写回");
        recovered.finished_at = Some(50);
        queue.push_test_jobs(vec![recovered]);
        merge_queue(&mut state, &queue, None, None);
        assert_eq!(state.outcomes["acct_1"].status, "success");
        assert_eq!(state.outcomes["acct_1"].category, None);
    }

    #[test]
    fn unstarted_cancelled_job_does_not_erase_previous_real_outcome() {
        let mut state = SummaryState::default();
        let mut queue = Queue::default();
        let mut failed = Job::queued("b1", "acct_1".into());
        failed.started_at = Some(10);
        failed.finish(
            "failed",
            "提交 2FA 动态码：账号已被封禁或停用，上游拒绝继续登录（HTTP 403）",
        );
        failed.finished_at = Some(20);
        queue.push_test_jobs(vec![failed]);
        merge_queue(&mut state, &queue, Some(("b1", 1)), None);
        assert_eq!(
            state.outcomes["acct_1"].category.as_deref(),
            Some("account_banned")
        );

        let mut cancelled = Job::queued("b2", "acct_1".into());
        cancelled.finish("cancelled", "已取消，尚未开始登录");
        cancelled.finished_at = Some(30);
        queue.push_test_jobs(vec![cancelled]);
        merge_queue(&mut state, &queue, Some(("b2", 1)), None);
        assert_eq!(state.outcomes["acct_1"].status, "failed");
        assert_eq!(
            state.outcomes["acct_1"].category.as_deref(),
            Some("account_banned")
        );
        assert_eq!(state.batch.as_ref().unwrap().results["acct_1"], "c");
    }

    #[test]
    fn summary_state_stays_within_budget_for_large_fleets() {
        let mut state = SummaryState {
            batch: Some(BatchState {
                request_id: "403b990e-a39d-4cdd-a6d8-4792dbbdc903".into(),
                submitted_at: Some(1),
                total: 1000,
                results: (0..1000)
                    .map(|i| (format!("acct_{i:032}"), "s".into()))
                    .collect(),
            }),
            outcomes: (0..1500)
                .map(|i| {
                    (
                        format!("acct_{i:032}"),
                        AccountOutcome {
                            request_id: format!("batch:acct_{i:032}"),
                            batch_id: "batch".into(),
                            status: "failed".into(),
                            step: "login_rejected".into(),
                            category: Some("email_verification".into()),
                            at: 1000 + i as u64,
                            automatic: false,
                            message: "邮箱验证码验证：上游要求邮箱验证码，当前任务不支持人工补码续跑（HTTP 200）"
                                .into(),
                        },
                    )
                })
                .collect(),
        };
        let packed = compact_state(&state, STATE_LIMIT).unwrap();
        assert!(serde_json::to_vec(&packed).unwrap().len() <= STATE_LIMIT);
        // Keep original unused mutation warning silent
        state.outcomes.clear();
    }
}
