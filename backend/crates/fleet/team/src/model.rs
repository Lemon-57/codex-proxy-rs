//! 状态归一化、成员关系、每日轮转、席位占位与对外脱敏视图。
//!
//! 标量/时间纯函数（不读状态）：`normalize_concurrency`、`normalize_kick_window`、
//! `normalize_kick_after_hours`、`normalize_daily_rotation_limit`、`local_date_key`、
//! `preview`、`workspace_id_key`。
//! 对象级助手（接收 `&Value` / `&mut Value`）：`daily_rotation_usage*`、
//! `daily_rotation_budget`、`consume_daily_rotation`、
//! `membership_for*`、`membership_history_for`、`latest_membership_history_for`、
//! `can_rejoin_team`、`is_child_member_of_team`、`child_has_active_team_membership`、
//! `seat_claims_for_mother`、`configured_team_key`、`seat_claim_matches_child`、
//! `public_gateway`、`public_child`、`public_team_owner_record`、
//! `configured_team_id`、`canonical_team_id`、`team_display_name`、
//! `primary_owner_record`、`promote_primary_owner`、`is_team_account`。
//! 状态级助手（接收 `&State` / `&mut State`）：`normalize_loaded_state`、
//! `workspace_visible_member_count`、`seat_claim_entries_for_workspace`、
//! `seat_claim_for_child`、`any_seat_claim_for_child`、`seat_claim_reservations`、
//! `reserve_seat_claim`、`release_seat_claim`、
//! `reconcile_seat_claims_with_members`、`public_mother`、`public_team`、
//! `public_history`、`public_state`、`find_mother`、`find_child`。

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Local};
use serde_json::{Map, Value};

use crate::{core::State, gateway, json, policy, rs};

macro_rules! json {
    ($($tokens:tt)+) => {
        serde_json::json!($($tokens)+)
    };
}

fn field_or(source: &Value, key: &str, fallback: Value) -> Value {
    source.get(key).cloned().unwrap_or(fallback)
}

fn truthy_text(source: &Value, key: &str) -> String {
    let value = json::at(source, key);
    if json::truthy(value) {
        json::text_of(value)
    } else {
        String::new()
    }
}

fn selected_text(source: &Value, key: &str) -> Option<String> {
    let value = json::at(source, key);
    json::truthy(value).then(|| json::text_of(value))
}

fn truthy_or_null(source: &Value, key: &str) -> Value {
    let value = json::at(source, key);
    if json::truthy(value) {
        value.clone()
    } else {
        Value::Null
    }
}

fn first_truthy_text(source: &Value, keys: &[&str], fallback: &str) -> String {
    for key in keys {
        let value = truthy_text(source, key);
        if !value.is_empty() {
            return value;
        }
    }
    fallback.to_owned()
}

fn object_or_empty(value: Option<&Value>) -> Value {
    value
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "调用方先把有限数约束到安全整数范围"
)]
fn clamped_floor_i64(number: f64, minimum: f64, maximum: f64) -> i64 {
    number.floor().clamp(minimum, maximum) as i64
}

fn normalize_settings(raw: &Value) -> Value {
    let mut settings = Map::new();
    for (key, fallback) in [
        ("autoRefill", json!(true)),
        ("threshold", json!(10)),
        ("checkInterval", json!(60)),
        ("kickOnExhausted", json!(true)),
        ("promoteJoinedAccounts", json!(true)),
    ] {
        settings.insert(key.to_owned(), field_or(raw, key, fallback));
    }
    settings.insert(
        "kickWindow".to_owned(),
        json!(normalize_kick_window(json::at(raw, "kickWindow"), "5h")),
    );
    settings.insert(
        "kickAfterHours".to_owned(),
        json!(normalize_kick_after_hours(
            json::at(raw, "kickAfterHours"),
            12
        )),
    );
    settings.insert("joinMode".to_owned(), json!("invite"));
    settings.insert(
        "concurrency".to_owned(),
        json!(normalize_concurrency(json::at(raw, "concurrency"), 3)),
    );
    // 原「推送到网关」的设置已并入网关分组设置：Team 成员分组沿用原 Team 推送分组
    let legacy_rs = json::at(json::at(raw, "integrations"), "rs");
    settings.insert(
        "gateway".to_owned(),
        gateway::normalize_settings(json::at(raw, "gateway"), legacy_rs),
    );
    Value::Object(settings)
}

fn normalize_seat_claims(mother: &Value, claims: &Value, now_iso: &str) -> Value {
    let fallback_workspace = first_truthy_text(mother, &["accountId", "team"], "");
    let items = claims
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter_map(|claim| {
            if !claim.is_object()
                || (!json::truthy(json::at(claim, "childId"))
                    && !json::truthy(json::at(claim, "email")))
            {
                return None;
            }
            let workspace_id =
                selected_text(claim, "workspaceId").unwrap_or_else(|| fallback_workspace.clone());
            let phase = first_truthy_text(claim, &["phase"], "accepted_pending_sync");
            let created_at = if json::truthy(json::at(claim, "createdAt")) {
                truthy_text(claim, "createdAt")
            } else {
                now_iso.to_owned()
            };
            let updated_at = if json::truthy(json::at(claim, "updatedAt")) {
                truthy_text(claim, "updatedAt")
            } else if json::truthy(json::at(claim, "createdAt")) {
                truthy_text(claim, "createdAt")
            } else {
                now_iso.to_owned()
            };
            let expires_at = truthy_text(claim, "expiresAt");
            Some(json!({
                "id": if json::truthy(json::at(claim, "id")) {
                    truthy_text(claim, "id")
                } else {
                    json::new_id()
                },
                "workspaceId": if workspace_id.is_empty() { Value::Null } else { json!(workspace_id) },
                "childId": truthy_or_null(claim, "childId"),
                "email": json::text(claim, "email"),
                "inviteId": truthy_or_null(claim, "inviteId"),
                "seatType": policy::normalize_seat_type(json::at(claim, "seatType"), "default"),
                "phase": phase,
                "createdAt": created_at,
                "expiresAt": if expires_at.is_empty() { Value::Null } else { json!(expires_at) },
                "updatedAt": updated_at,
                "acceptedAt": truthy_or_null(claim, "acceptedAt"),
                "error": truthy_or_null(claim, "error"),
            }))
        })
        .collect::<Vec<_>>();
    Value::Array(items)
}

fn normalize_mother(raw: &Value, now_iso: &str) -> Value {
    let mut mother = raw.clone();
    let id = json::text(raw, "id");
    let team = first_truthy_text(raw, &["accountId", "team"], &id);
    json::set(&mut mother, "team", json!(team));
    let team_name = first_truthy_text(raw, &["teamName", "displayName"], "");
    json::set(&mut mother, "teamName", json!(team_name));
    json::set(
        &mut mother,
        "rotationMode",
        json!(if json::text(raw, "rotationMode") == "rotating" {
            "rotating"
        } else {
            "fixed"
        }),
    );
    json::set(
        &mut mother,
        "rotationEnabled",
        json!(policy::normalize_team_rotation_enabled(
            json::at(raw, "rotationEnabled"),
            true
        )),
    );
    json::set(
        &mut mother,
        "inviteSeatType",
        json!(policy::normalize_invite_seat_type(
            json::at(raw, "inviteSeatType"),
            "auto"
        )),
    );
    json::set(
        &mut mother,
        "dailyRotationLimit",
        json!(normalize_daily_rotation_limit(
            json::at(raw, "dailyRotationLimit"),
            3
        )),
    );
    let primary_owner_email = first_truthy_text(raw, &["primaryOwnerEmail", "email"], "");
    json::set(&mut mother, "primaryOwnerEmail", json!(primary_owner_email));
    json::set(&mut mother, "tokenScope", json!("team"));
    json::set(
        &mut mother,
        "planType",
        json!(first_truthy_text(raw, &["planType"], "team")),
    );
    let last_transfer = json::at(&mother, "lastTransfer").clone();
    if last_transfer.is_object()
        && last_transfer.get("poolAccount").is_none()
        && last_transfer.get("rsPush").is_some()
    {
        let mut migrated = last_transfer;
        let previous = json::del(&mut migrated, "rsPush").unwrap_or(Value::Null);
        json::set(&mut migrated, "poolAccount", previous);
        json::set(&mut mother, "lastTransfer", migrated);
    }
    let seat_claims = normalize_seat_claims(raw, json::at(raw, "seatClaims"), now_iso);
    json::set(&mut mother, "seatClaims", seat_claims);
    mother
}

fn normalize_child(raw: &Value) -> Value {
    let mut child = raw.clone();
    json::set(
        &mut child,
        "workspaceTokens",
        object_or_empty(raw.get("workspaceTokens")),
    );
    json::set(
        &mut child,
        "teamAuthSessions",
        object_or_empty(raw.get("teamAuthSessions")),
    );
    json::set(&mut child, "tokenScope", json!("free"));
    json::set(&mut child, "accountType", json!("free"));
    let plan = if json::lower_at(raw, "plan") == "team" {
        json!("free")
    } else if json::truthy(json::at(raw, "plan")) {
        json::at(raw, "plan").clone()
    } else {
        json!("free")
    };
    json::set(&mut child, "plan", plan);
    child
}

pub(crate) fn normalize_loaded_state(st: &mut State) {
    let now_ms = json::now_ms();
    let now_iso = json::iso_from_ms(now_ms);
    st.settings = normalize_settings(&st.settings);
    st.mothers = st
        .mothers
        .drain(..)
        .filter(|mother| mother.is_object())
        .map(|mother| normalize_mother(&mother, &now_iso))
        .collect();
    st.children = st
        .children
        .drain(..)
        .filter(|child| {
            child.is_object() && json::at(child, "transferTransient").as_bool() != Some(true)
        })
        .map(|child| normalize_child(&child))
        .collect();
    st.history.retain(Value::is_object);
    st.history.truncate(200);
    if !st.meta.is_object() {
        st.meta = json!({});
    }
    if !json::at(&st.meta, "rsTokenHandoffs").is_object() {
        json::set(&mut st.meta, "rsTokenHandoffs", json!({}));
    }
    if !json::truthy(json::at(&st.meta, "updatedAt")) {
        json::set(&mut st.meta, "updatedAt", json!(now_iso));
    }
}

pub(crate) fn normalize_concurrency(value: &Value, fallback: i64) -> i64 {
    json::num_of(value).map_or(fallback, |number| clamped_floor_i64(number, 1.0, 10.0))
}

pub(crate) fn normalize_kick_window(value: &Value, fallback: &str) -> String {
    let value = json::text_of(value);
    if matches!(value.as_str(), "5h" | "7d" | "time") {
        value
    } else {
        fallback.to_owned()
    }
}

pub(crate) fn normalize_kick_after_hours(value: &Value, fallback: i64) -> i64 {
    json::num_of(value).map_or(fallback, |number| clamped_floor_i64(number, 1.0, 720.0))
}

pub(crate) fn normalize_daily_rotation_limit(value: &Value, fallback: i64) -> i64 {
    json::num_of(value).map_or(fallback, |number| clamped_floor_i64(number, 1.0, 100.0))
}

pub(crate) fn local_date_key(date: DateTime<Local>) -> String {
    date.date_naive().format("%Y-%m-%d").to_string()
}

fn rotation_usage_for(mother: &Value, date: &str) -> Value {
    let stored = json::at(mother, "dailyRotationUsage");
    let count = if json::text(stored, "date") == date {
        json::num(stored, "count").map_or(0, |number| clamped_floor_i64(number, 0.0, 9.0e18))
    } else {
        0
    };
    json!({ "date": date, "count": count })
}

pub(crate) fn daily_rotation_usage(mother: &Value) -> Value {
    rotation_usage_for(mother, &local_date_key(Local::now()))
}

pub(crate) fn daily_rotation_usage_mut(mother: &mut Value) -> Value {
    let usage = daily_rotation_usage(mother);
    json::set(mother, "dailyRotationUsage", usage.clone());
    usage
}

pub(crate) fn daily_rotation_budget(mother: &Value) -> Value {
    let limit = normalize_daily_rotation_limit(json::at(mother, "dailyRotationLimit"), 3);
    let usage = daily_rotation_usage(mother);
    let count = json::int(&usage, "count").unwrap_or(0);
    json!({
        "date": json::text(&usage, "date"),
        "count": count,
        "limit": limit,
        "remaining": (limit - count).max(0),
    })
}

pub(crate) fn consume_daily_rotation(mother: &mut Value) -> Value {
    let mut usage = daily_rotation_usage_mut(mother);
    let count = json::int(&usage, "count").unwrap_or(0).saturating_add(1);
    json::set(&mut usage, "count", json!(count));
    json::set(mother, "dailyRotationUsage", usage);
    daily_rotation_budget(mother)
}

pub(crate) fn preview(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let characters = value.chars().collect::<Vec<_>>();
    if characters.len() <= 12 {
        let prefix = characters.iter().take(3).collect::<String>();
        format!("{prefix}...")
    } else {
        let prefix = characters.iter().take(8).collect::<String>();
        let suffix = characters
            .iter()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        format!("{prefix}...{suffix}")
    }
}

fn membership_team_key(item: &Value) -> String {
    selected_text(item, "team").map_or_else(
        || workspace_id_key(&truthy_text(item, "workspaceId")),
        |team| workspace_id_key(&team),
    )
}

pub(crate) fn membership_for<'a>(child: &'a Value, team_id: &str) -> Option<&'a Value> {
    if team_id.is_empty() {
        return None;
    }
    let team_key = workspace_id_key(team_id);
    json::arr(child, "workspaceHistory").iter().find(|item| {
        membership_team_key(item) == team_key && json::text(item, "status") == "active"
    })
}

pub(crate) fn membership_for_mut<'a>(
    child: &'a mut Value,
    team_id: &str,
    create: bool,
) -> Option<&'a mut Value> {
    if team_id.is_empty() {
        return None;
    }
    let team_key = workspace_id_key(team_id);
    let history = json::array_at(child, "workspaceHistory");
    let found = history.iter().position(|item| {
        membership_team_key(item) == team_key && json::text(item, "status") == "active"
    });
    if let Some(index) = found {
        return history.get_mut(index);
    }
    if create {
        history.push(json!({
            "team": team_id,
            "joinedAt": json::now_iso(),
            "status": "active",
        }));
        return history.last_mut();
    }
    None
}

pub(crate) fn membership_history_for(child: &Value, team_id: &str) -> Vec<Value> {
    if team_id.is_empty() {
        return Vec::new();
    }
    let team_key = workspace_id_key(team_id);
    json::arr(child, "workspaceHistory")
        .iter()
        .filter(|item| item.is_object() && membership_team_key(item) == team_key)
        .cloned()
        .collect()
}

pub(crate) fn latest_membership_history_for(child: &Value, team_id: &str) -> Option<Value> {
    membership_history_for(child, team_id).pop()
}

pub(crate) fn can_rejoin_team(child: &Value, team_id: &str) -> bool {
    if team_id.is_empty() || !child.is_object() {
        return false;
    }
    if matches!(json::text(child, "banStatus").as_str(), "banned")
        || json::text(child, "status") == "banned"
    {
        return false;
    }
    let history = membership_history_for(child, team_id);
    if history
        .iter()
        .any(|entry| json::text(entry, "status") == "active")
    {
        return false;
    }
    let last = history
        .iter()
        .rev()
        .find(|entry| matches!(json::text(entry, "status").as_str(), "kicked" | "cooldown"));
    let Some(last) = last else {
        return true;
    };
    if let Some(retry_at) = json::parse_ms(&json::text(last, "retryAfter")) {
        return retry_at <= json::now_ms();
    }
    if matches!(json::text(last, "reason").as_str(), "quota_5h" | "quota_7d") {
        return json::at(last, "rejoinEligible").as_bool() == Some(true);
    }
    json::at(last, "rejoinEligible").as_bool() != Some(false)
}

pub(crate) fn is_child_member_of_team(child: &Value, team_id: &str) -> bool {
    if team_id.is_empty() || !child.is_object() {
        return false;
    }
    let history = membership_history_for(child, team_id);
    if history
        .iter()
        .any(|entry| json::text(entry, "status") == "active")
    {
        return true;
    }
    workspace_id_key(&json::text(child, "team")) == workspace_id_key(team_id)
        && json::text(child, "status") != "kicked"
        && !history
            .iter()
            .any(|entry| matches!(json::text(entry, "status").as_str(), "kicked" | "cooldown"))
}

pub(crate) fn child_has_active_team_membership(child: &Value) -> bool {
    let history = json::arr(child, "workspaceHistory");
    if history.iter().any(|entry| {
        json::truthy(json::at(entry, "team")) && json::text(entry, "status") == "active"
    }) {
        return true;
    }
    let team = json::at(child, "team");
    if !json::truthy(team) {
        return false;
    }
    !history.iter().any(|entry| {
        json::at(entry, "team") == team
            && matches!(json::text(entry, "status").as_str(), "kicked" | "cooldown")
    })
}

pub(crate) fn seat_claims_for_mother(mother: &Value) -> &[Value] {
    json::arr(mother, "seatClaims")
}

pub(crate) fn workspace_id_key(value: &str) -> String {
    json::lower(value)
}

pub(crate) fn configured_team_key(mother: &Value) -> String {
    workspace_id_key(&configured_team_id(mother))
}

fn team_member_is_active(member: &Value) -> bool {
    let has_identity = ["email", "id", "accountUserId"]
        .iter()
        .any(|key| json::truthy(json::at(member, key)));
    has_identity && !json::truthy(json::at(member, "deactivatedTime"))
}

pub(crate) fn workspace_visible_member_count(st: &State, mother: &Value) -> usize {
    let team_key = configured_team_key(mother);
    if team_key.is_empty() {
        return json::arr(mother, "members")
            .iter()
            .filter(|member| team_member_is_active(member))
            .count();
    }
    st.mothers
        .iter()
        .filter(|candidate| configured_team_key(candidate) == team_key)
        .map(|candidate| {
            json::arr(candidate, "members")
                .iter()
                .filter(|member| team_member_is_active(member))
                .count()
        })
        .max()
        .unwrap_or(0)
}

fn claim_workspace_key(mother: &Value, claim: &Value) -> String {
    selected_text(claim, "workspaceId").map_or_else(
        || configured_team_key(mother),
        |workspace| workspace_id_key(&workspace),
    )
}

pub(crate) fn seat_claim_entries_for_workspace(st: &State, mother: &Value) -> Vec<Value> {
    let team_key = configured_team_key(mother);
    if team_key.is_empty() {
        return seat_claims_for_mother(mother)
            .iter()
            .map(|claim| json!({ "mother": mother, "claim": claim }))
            .collect();
    }
    st.mothers
        .iter()
        .flat_map(|candidate| {
            seat_claims_for_mother(candidate)
                .iter()
                .filter(|claim| claim_workspace_key(candidate, claim) == team_key)
                .map(|claim| json!({ "mother": candidate, "claim": claim }))
                .collect::<Vec<_>>()
        })
        .collect()
}

pub(crate) fn seat_claim_matches_child(claim: &Value, child: &Value) -> bool {
    let child_id = json::text(child, "id");
    let email = json::lower_at(child, "email");
    (!child_id.is_empty() && json::text(claim, "childId") == child_id)
        || (!email.is_empty() && json::lower_at(claim, "email") == email)
}

pub(crate) fn seat_claim_for_child(st: &State, mother: &Value, child: &Value) -> Option<Value> {
    seat_claim_entries_for_workspace(st, mother)
        .into_iter()
        .find(|entry| seat_claim_matches_child(json::at(entry, "claim"), child))
        .and_then(|entry| entry.get("claim").cloned())
}

pub(crate) fn seat_claim_reservations(st: &State, mother: &Value) -> Value {
    let mut reservations = Map::new();
    reservations.insert("default".to_owned(), json!(0));
    reservations.insert("prolite".to_owned(), json!(0));
    for entry in seat_claim_entries_for_workspace(st, mother) {
        let claim = json::at(&entry, "claim");
        let seat_type = policy::normalize_seat_type(json::at(claim, "seatType"), "default");
        let next = reservations
            .get(&seat_type)
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .saturating_add(1);
        reservations.insert(seat_type, json!(next));
    }
    Value::Object(reservations)
}

fn reserve_claim_in_array(
    mother: &mut Value,
    child: &Value,
    seat_type: &str,
    invite_id: Option<&str>,
    workspace_id: &str,
    timestamp: &str,
    expires_at: &str,
) -> Option<Value> {
    let claims = json::array_at(mother, "seatClaims");
    if let Some(claim) = claims
        .iter_mut()
        .find(|claim| seat_claim_matches_child(claim, child))
    {
        if let Some(invite_id) = invite_id.filter(|value| !value.is_empty()) {
            json::set(claim, "inviteId", json!(invite_id));
        } else if !json::truthy(json::at(claim, "inviteId")) {
            json::set(claim, "inviteId", Value::Null);
        }
        json::set(claim, "seatType", json!(seat_type));
        json::set(claim, "phase", json!("approval_pending"));
        json::set(claim, "expiresAt", json!(expires_at));
        json::set(claim, "updatedAt", json!(timestamp));
        return Some(claim.clone());
    }
    let claim = json!({
        "id": json::new_id(),
        "workspaceId": if workspace_id.is_empty() { Value::Null } else { json!(workspace_id) },
        "childId": truthy_or_null(child, "id"),
        "email": json::text(child, "email"),
        "inviteId": invite_id.filter(|value| !value.is_empty()),
        "seatType": seat_type,
        "phase": "approval_pending",
        "createdAt": timestamp,
        "expiresAt": expires_at,
        "updatedAt": timestamp,
    });
    claims.push(claim.clone());
    Some(claim)
}

pub(crate) fn reserve_seat_claim(
    st: &mut State,
    mother_id: &str,
    child: &Value,
    seat_type: &str,
    invite_id: Option<&str>,
    workspace_id: Option<&str>,
) -> Option<Value> {
    let source = st.mother(mother_id)?.clone();
    let team_key = configured_team_key(&source);
    let now_ms = json::now_ms();
    let timestamp = json::iso_from_ms(now_ms);
    let normalized_seat = policy::normalize_seat_type(&json!(seat_type), "default");
    let expires_at = policy::seat_claim_expires_at("approval_pending", now_ms);
    let explicit_workspace = workspace_id.map(|value| value.trim().to_owned());
    if team_key.is_empty() {
        let workspace = explicit_workspace.unwrap_or_else(|| configured_team_id(&source));
        let mut result = None;
        let updated = st.update_mother(mother_id, |mother| {
            result = reserve_claim_in_array(
                mother,
                child,
                &normalized_seat,
                invite_id,
                &workspace,
                &timestamp,
                &expires_at,
            );
        });
        return if updated { result } else { None };
    }
    for candidate in &mut st.mothers {
        if configured_team_key(candidate) != team_key {
            continue;
        }
        let claims = json::array_at(candidate, "seatClaims");
        if let Some(claim) = claims.iter_mut().find(|claim| {
            let claim_workspace = truthy_text(claim, "workspaceId");
            let claim_workspace = if claim_workspace.is_empty() {
                team_key.clone()
            } else {
                workspace_id_key(&claim_workspace)
            };
            claim_workspace == team_key && seat_claim_matches_child(claim, child)
        }) {
            if let Some(invite_id) = invite_id.filter(|value| !value.is_empty()) {
                json::set(claim, "inviteId", json!(invite_id));
            } else if !json::truthy(json::at(claim, "inviteId")) {
                json::set(claim, "inviteId", Value::Null);
            }
            json::set(claim, "seatType", json!(normalized_seat));
            json::set(claim, "phase", json!("approval_pending"));
            json::set(claim, "expiresAt", json!(expires_at));
            json::set(claim, "updatedAt", json!(timestamp));
            return Some(claim.clone());
        }
    }
    let workspace = explicit_workspace.unwrap_or_else(|| configured_team_id(&source));
    let mut created = None;
    st.update_mother(mother_id, |mother| {
        created = reserve_claim_in_array(
            mother,
            child,
            &normalized_seat,
            invite_id,
            &workspace,
            &timestamp,
            &expires_at,
        );
    });
    created
}

pub(crate) fn release_seat_claim(st: &mut State, claim: &Value) {
    if !claim.is_object() {
        return;
    }
    let id = json::text(claim, "id");
    if id.is_empty() {
        return;
    }
    for mother in &mut st.mothers {
        let claims = json::array_at(mother, "seatClaims");
        claims.retain(|entry| json::text(entry, "id") != id);
    }
}

pub(crate) fn reconcile_seat_claims_with_members(st: &mut State, mother_id: &str, members: &Value) {
    let Some(members) = members.as_array() else {
        return;
    };
    let Some(source) = st.mother(mother_id) else {
        return;
    };
    let team_key = configured_team_key(source);
    let active = members
        .iter()
        .filter(|member| team_member_is_active(member))
        .collect::<Vec<_>>();
    let emails = active
        .iter()
        .map(|member| json::lower_at(member, "email"))
        .filter(|email| !email.is_empty())
        .collect::<HashSet<_>>();
    let ids = active
        .iter()
        .flat_map(|member| {
            [json::at(member, "id"), json::at(member, "accountUserId")]
                .into_iter()
                .filter(|value| json::truthy(value))
                .map(json::text_of)
        })
        .collect::<HashSet<_>>();
    let children = st
        .children
        .iter()
        .filter_map(|child| {
            let id = json::text(child, "id");
            (!id.is_empty()).then(|| {
                (
                    id,
                    (
                        truthy_text(child, "memberId"),
                        truthy_text(child, "accountUserId"),
                    ),
                )
            })
        })
        .collect::<HashMap<_, _>>();
    let now_ms = json::now_ms();
    for candidate in &mut st.mothers {
        let candidate_team_key = configured_team_key(candidate);
        let claims = json::array_at(candidate, "seatClaims");
        claims.retain(|claim| {
            let claim_key = selected_text(claim, "workspaceId").map_or_else(
                || candidate_team_key.clone(),
                |value| workspace_id_key(&value),
            );
            if claim_key != team_key {
                return true;
            }
            if policy::is_seat_claim_expired(claim, now_ms) {
                return false;
            }
            let email = json::lower_at(claim, "email");
            if !email.is_empty() && emails.contains(&email) {
                return false;
            }
            let child_id = truthy_text(claim, "childId");
            if let Some((member_id, account_user_id)) = children.get(&child_id)
                && ((!member_id.is_empty() && ids.contains(member_id))
                    || (!account_user_id.is_empty() && ids.contains(account_user_id)))
            {
                return false;
            }
            true
        });
    }
}

fn copy_fields(source: &Value, target: &mut Value, keys: &[&str]) {
    let Some(source) = source.as_object() else {
        return;
    };
    let Some(target) = target.as_object_mut() else {
        return;
    };
    for key in keys {
        if let Some(value) = source.get(*key) {
            target.insert((*key).to_owned(), value.clone());
        }
    }
}

fn non_null_field(source: &Value, key: &str) -> Value {
    match source.get(key) {
        Some(value) if !value.is_null() => value.clone(),
        _ => Value::Null,
    }
}

const PUBLIC_METADATA_FIELDS: &[&str] = &[
    "seatSource",
    "id",
    "email",
    "name",
    "role",
    "seatType",
    "seat_type",
    "memberId",
    "member_id",
    "accountUserId",
    "account_user_id",
    "userId",
    "chatgptUserId",
    "verifiedEmail",
    "verified_email",
    "team",
    "teamId",
    "workspaceId",
    "childId",
    "motherId",
    "scope",
    "scopeKey",
    "accountId",
    "type",
    "label",
    "status",
    "state",
    "phase",
    "code",
    "errorCode",
    "message",
    "error",
    "reason",
    "source",
    "result",
    "action",
    "detail",
    "enabled",
    "ok",
    "banned",
    "limitReached",
    "pendingSync",
    "rejoinEligible",
    "willRenew",
    "isDelinquent",
    "planType",
    "billingPeriod",
    "current",
    "account",
    "from",
    "to",
    "groupName",
    "rsAccountId",
    "at",
    "time",
    "createdAt",
    "updatedAt",
    "startedAt",
    "endedAt",
    "attemptedAt",
    "joinedAt",
    "removedAt",
    "cooldownAt",
    "retryAfter",
    "detectedAt",
    "confirmedAt",
    "clearedAt",
    "lastAttemptAt",
    "fetchedAt",
    "finishedAt",
    "submittedAt",
    "activeStart",
    "activeUntil",
    "createdTime",
    "created_time",
    "deactivatedTime",
    "deactivated_time",
    "quotaUpdatedAt",
    "lastQuotaCheckAt",
    "expiresAt",
    "quota5hResetAt",
    "quota7dResetAt",
    "seats",
    "seatsEntitled",
    "seatsInUse",
    "used",
    "total",
    "paid",
    "available",
    "held",
    "assigned",
    "default",
    "prolite",
    "usage_based",
    "limit",
    "remaining",
    "count",
    "durationMs",
    "durationMinutes",
    "concurrencyLimit",
    "weight",
    "latencyMs",
    "quota5h",
    "quota7d",
    "usedPercent",
    "resetAfterSeconds",
    "windowMinutes",
    "resetAt",
    "acceptedSeats",
    "pendingSetup",
    "pushed",
    "existed",
    "conflicts",
    "failed",
    "pushFailed",
    "unfilledSeats",
    "kicked",
    "joined",
    "kickFailures",
    "joinFailures",
    "rotationMode",
    "rotationEnabled",
    "inviteSeatType",
    "dailyRotationLimit",
    "dailyRotationUsage",
    "steps",
    "summary",
    "flow",
    "primary",
    "secondary",
    "quotaSnapshot",
    "creditLimits",
    "seatCapacity",
    "seat_capacity",
    "seatSnapshot",
    "subscription",
    "poolAccount",
    "rotationProgress",
    "isScimManaged",
    "is_scim_managed",
    "creationSource",
    "creation_source",
    "pendingSeatType",
    "reclaimableSeatType",
    "joinStatus",
    "ownerRoleStatus",
    "quotaStatus",
    "quotaStatusWindow",
    "teamAuthRetryAfter",
    "teamAuthLastError",
    "teamAuthFailures",
    "teamAuthTerminal",
    "rsReauth",
    "recheck",
    "workspaceTokenStatus",
    "workspaceTokenUpdatedAt",
    "lastProbe",
];

fn public_metadata(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut projected = Map::new();
            for key in PUBLIC_METADATA_FIELDS {
                let Some(value) = object.get(*key) else {
                    continue;
                };
                let value = if matches!(*key, "message" | "error" | "reason" | "detail") {
                    match value.as_str() {
                        Some(text) => json!(rs::redact_message(text)),
                        None => public_metadata(value),
                    }
                } else {
                    public_metadata(value)
                };
                projected.insert((*key).to_owned(), value);
            }
            Value::Object(projected)
        }
        Value::Array(items) => Value::Array(items.iter().map(public_metadata).collect()),
        _ => value.clone(),
    }
}

fn project_public_fields(target: &mut Value, keys: &[&str]) {
    for key in keys {
        let Some(value) = target.get(*key).cloned() else {
            continue;
        };
        json::set(target, key, public_metadata(&value));
    }
}

fn credentials_status(mother: &Value) -> Value {
    let access_token = json::truthy(json::at(mother, "accessToken"));
    json!({
        "hasPassword": json::truthy(json::at(mother, "password")),
        "hasTotp": json::truthy(json::at(mother, "totp")) || json::truthy(json::at(mother, "secret")),
        "hasAccessToken": access_token,
    })
}

fn safe_token(source: &Value) -> String {
    let access_token = json::text(source, "accessToken");
    if !access_token.is_empty() {
        return preview(&access_token);
    }
    let token = json::s(source, "token");
    if token.starts_with('待') {
        token.to_owned()
    } else {
        preview(token)
    }
}

fn public_joined_teams(child: &Value) -> Vec<Value> {
    let mut joined = json::arr(child, "workspaceHistory")
        .iter()
        .filter(|entry| entry.is_object())
        .filter_map(|entry| {
            let team = first_truthy_text(entry, &["team", "workspaceId"], "");
            if team.is_empty() {
                return None;
            }
            Some(json!({
                "team": team,
                "status": first_truthy_text(entry, &["status"], "unknown"),
                "joinedAt": truthy_or_null(entry, "joinedAt"),
                "removedAt": truthy_or_null(entry, "removedAt"),
                "cooldownAt": truthy_or_null(entry, "cooldownAt"),
                "retryAfter": truthy_or_null(entry, "retryAfter"),
                "rejoinEligible": non_null_field(entry, "rejoinEligible"),
                "reason": truthy_or_null(entry, "reason"),
                "seatType": truthy_or_null(entry, "seatType"),
                "quota5h": non_null_field(entry, "quota5h"),
                "quota7d": non_null_field(entry, "quota7d"),
                "quotaUpdatedAt": truthy_or_null(entry, "quotaUpdatedAt"),
                "quota5hResetAt": truthy_or_null(entry, "quota5hResetAt"),
                "quota7dResetAt": truthy_or_null(entry, "quota7dResetAt"),
                "quotaVerified": json::ok(json::at(entry,"lastProbe")),
                "teamAuthTerminal": public_metadata(&crate::auth::active_team_auth_terminal(child,&team).unwrap_or(Value::Null)),
                "rsReauth": public_metadata(json::at(entry, "rsReauth")),
            }))
        })
        .collect::<Vec<_>>();
    let legacy_team = json::s(child, "team");
    if !legacy_team.is_empty()
        && !joined.iter().any(|entry| {
            json::s(entry, "team") == legacy_team && json::s(entry, "status") == "active"
        })
        && !joined.iter().any(|entry| {
            json::s(entry, "team") == legacy_team
                && matches!(json::s(entry, "status"), "kicked" | "cooldown")
        })
    {
        joined.push(json!({
            "team": legacy_team,
            "status": "active",
            "joinedAt": truthy_or_null(child, "joinedAt"),
            "removedAt": null,
            "cooldownAt": null,
            "retryAfter": null,
            "rejoinEligible": null,
            "reason": null,
            "seatType": truthy_or_null(json::at(child, "memberSnapshot"), "seatType"),
            "quota5h": non_null_field(child, "quota5h"),
            "quota7d": non_null_field(child, "quota7d"),
            "quotaUpdatedAt": truthy_or_null(child, "lastQuotaCheckAt"),
        }));
    }
    joined
}

/// 网关账号摘要的对外视图：账号 ID、角色、分组、套餐与状态；不含凭据
pub(crate) fn public_gateway(summary: &Value) -> Value {
    if !summary.is_object() {
        return Value::Null;
    }
    let groups = json::arr(summary, "groups")
        .iter()
        .map(|group| json!({ "id": json::text(group, "id"), "name": json::text(group, "name") }))
        .collect::<Vec<_>>();
    json!({
        "accountId": truthy_or_null(summary, "accountId"),
        "role": first_truthy_text(summary, &["role"], "unknown"),
        "groups": groups,
        "workspaceId": truthy_or_null(summary, "workspaceId"),
        "planType": truthy_or_null(summary, "planType"),
        "healthy":gateway::summary_healthy(summary) && !json::s(summary,"status").is_empty(),
        "groupMismatch":json::flag(summary,"groupMismatch"),
        "workspaceMismatch":json::flag(summary,"workspaceMismatch"),
        "enabled": summary.get("enabled").and_then(Value::as_bool),
        "status": truthy_or_null(summary, "status"),
        "errorReason": truthy_or_null(summary, "errorReason"),
        "checkedAt": truthy_or_null(summary, "checkedAt"),
        "quota5h": gateway::current_window(summary, "5h"),
        "quota7d": gateway::current_window(summary, "7d"),
        "quotaRefreshedAt": json::at(json::at(summary, "quota"), "refreshedAt").as_str(),
        "deletedAt": truthy_or_null(summary, "deletedAt"),
        "stale": summary.get("stale").and_then(Value::as_bool) == Some(true),
        "checkError": truthy_or_null(summary, "checkError"),
    })
}

/// 待释放网关记录：只带白名单字段，不含任何令牌
pub(crate) fn public_gateway_release(release: &Value) -> Value {
    if !release.is_object() {
        return Value::Null;
    }
    let last_error = json::at(release, "lastError");
    json!({
        "motherId": json::text(release, "motherId"),
        "team": json::text(release, "team"),
        "workspaceId": json::text(release, "workspaceId"),
        "accountId": truthy_or_null(release, "accountId"),
        "banned": json::at(release, "banned").as_bool() == Some(true),
        "since": truthy_or_null(release, "since"),
        "attempts": json::int(release, "attempts").unwrap_or(0),
        "lastError": if last_error.is_object() {
            json!({
                "code": json::text(last_error, "code"),
                "message": rs::redact_message(&json::text(last_error, "message")),
            })
        } else {
            Value::Null
        },
        "updatedAt": truthy_or_null(release, "updatedAt"),
    })
}

const PUBLIC_CHILD_FIELDS: &[&str] = &[
    "authorizationResult",
    "id",
    "email",
    "name",
    "accountId",
    "chatgptUserId",
    "deviceId",
    "plan",
    "planType",
    "status",
    "accountStatus",
    "team",
    "workspaceHistory",
    "joinedAt",
    "nextRetry",
    "createdAt",
    "importedAt",
    "source",
    "clientId",
    "organizationId",
    "expiresAt",
    "subscriptionExpiresAt",
    "concurrency",
    "priority",
    "rateMultiplier",
    "autoPauseOnExpired",
    "memberId",
    "member_id",
    "accountUserId",
    "account_user_id",
    "memberSnapshot",
    "joinStatus",
    "ownerRoleStatus",
    "ownerRoleUpdatedAt",
    "ownerRoleError",
    "pendingInviteId",
    "pendingWorkspaceId",
    "quota5hResetAfterSeconds",
    "quota7dResetAfterSeconds",
    "quota5hResetAt",
    "quota7dResetAt",
    "quotaUpdatedAt",
    "lastProbe",
    "lastQuotaCheckAt",
    "loginStatus",
    "loginMessage",
    "loginAttemptedAt",
    "loginErrorCode",
    "teamLoginStatus",
    "teamLoginMessage",
    "teamLoginAttemptedAt",
    "teamAuthAttemptedAt",
    "freeAccessTokenRejectedAt",
    "banReason",
    "banEvidence",
    "banSignal",
    "banSource",
    "banEpoch",
    "rejoinEligible",
    "retryReason",
    "workspaceTokenStatus",
    "teamAuthRetryAfter",
    "teamAuthLastError",
    "workspaceTokenUpdatedAt",
];

pub(crate) fn public_child(child: &Value, team_id: Option<&str>) -> Value {
    let mut public = json!({});
    copy_fields(child, &mut public, PUBLIC_CHILD_FIELDS);
    project_public_fields(
        &mut public,
        &[
            "memberSnapshot",
            "workspaceHistory",
            "ownerRoleError",
            "lastProbe",
            "banEvidence",
            "banSignal",
        ],
    );
    for key in ["loginMessage", "teamLoginMessage", "teamAuthLastError"] {
        if let Some(text) = public.get(key).and_then(Value::as_str).map(str::to_owned) {
            json::set(&mut public, key, json!(rs::redact_message(&text)));
        }
    }
    let membership = team_id.and_then(|team_id| membership_for(child, team_id));
    let access_token = json::truthy(json::at(child, "accessToken"));
    let refresh_token = json::truthy(json::at(child, "refreshToken"));
    let password = json::truthy(json::at(child, "password"));
    let token_string = json::s(child, "token");
    let token_ready = !token_string.is_empty() && !token_string.starts_with('待');
    let has_access_token = access_token || token_ready;
    let can_acquire =
        access_token || refresh_token || (json::truthy(json::at(child, "email")) && password);
    let quota5h = membership
        .and_then(|entry| {
            let value = non_null_field(entry, "quota5h");
            (!value.is_null()).then_some(value)
        })
        .or_else(|| {
            let value = non_null_field(child, "quota5h");
            (!value.is_null()).then_some(value)
        })
        .unwrap_or(Value::Null);
    let quota7d = membership
        .and_then(|entry| {
            let value = non_null_field(entry, "quota7d");
            (!value.is_null()).then_some(value)
        })
        .or_else(|| {
            let value = non_null_field(child, "quota7d");
            (!value.is_null()).then_some(value)
        })
        .unwrap_or(Value::Null);
    let quota_snapshot = membership
        .and_then(|entry| {
            let value = json::at(entry, "quotaSnapshot");
            json::truthy(value).then(|| value.clone())
        })
        .or_else(|| {
            let value = json::at(child, "quotaSnapshot");
            json::truthy(value).then(|| value.clone())
        })
        .unwrap_or(Value::Null);
    let seat_type = membership
        .and_then(|entry| {
            let value = json::at(entry, "seatType");
            json::truthy(value).then(|| value.clone())
        })
        .or_else(|| {
            let value = json::at(json::at(child, "memberSnapshot"), "seatType");
            json::truthy(value).then(|| value.clone())
        })
        .or_else(|| {
            let value = json::at(child, "seatType");
            json::truthy(value).then(|| value.clone())
        })
        .unwrap_or(Value::Null);
    let account_type = if json::lower_at(child, "plan") == "team" {
        "team"
    } else {
        "free"
    };
    let login_status = if json::truthy(json::at(child, "loginStatus")) {
        json::text(child, "loginStatus")
    } else if access_token {
        "ready".to_owned()
    } else if password {
        "login_required".to_owned()
    } else {
        "credentials_required".to_owned()
    };
    let browser_required = json::truthy(json::at(child, "loginBrowserRequired"));
    let banned = matches!(json::text(child, "banStatus").as_str(), "banned")
        || json::text(child, "status") == "banned";
    json::set(&mut public, "quota5h", quota5h);
    json::set(&mut public, "quota7d", quota7d);
    json::set(
        &mut public,
        "quotaSnapshot",
        public_metadata(&quota_snapshot),
    );
    json::set(&mut public, "seatType", seat_type);
    json::set(&mut public, "token", json!(safe_token(child)));
    json::set(&mut public, "hasAccessToken", json!(has_access_token));
    json::set(&mut public, "accountType", json!(account_type));
    json::set(
        &mut public,
        "credentialsStatus",
        json!({
            "hasPassword": password,
            "hasTotp": json::truthy(json::at(child, "totp")) || json::truthy(json::at(child, "secret")),
            "hasAccessToken": has_access_token,
            "hasRefreshToken": refresh_token,
            "canAcquire": can_acquire,
        }),
    );
    json::set(
        &mut public,
        "login",
        json!({
            "status": login_status,
            "message": rs::redact_message(&json::text(child, "loginMessage")),
            "browserRequired": browser_required,
            "authUrl": if browser_required { truthy_or_null(child, "loginUrl") } else { Value::Null },
            "lastAttemptAt": truthy_or_null(child, "loginAttemptedAt"),
        }),
    );
    json::set(
        &mut public,
        "gateway",
        public_gateway(json::at(child, "gateway")),
    );
    json::set(
        &mut public,
        "gatewayRelease",
        public_gateway_release(json::at(child, "gatewayRelease")),
    );
    json::set(&mut public, "tokenScope", json!("free"));
    json::set(
        &mut public,
        "banStatus",
        json!(if banned { "banned" } else { "clear" }),
    );
    json::set(&mut public, "bannedAt", truthy_or_null(child, "bannedAt"));
    json::set(
        &mut public,
        "banConfirmedAt",
        truthy_or_null(child, "banConfirmedAt"),
    );
    json::set(
        &mut public,
        "banReason",
        json!(rs::redact_message(&truthy_text(child, "banReason"))),
    );
    json::set(
        &mut public,
        "joinedTeams",
        json!(public_joined_teams(child)),
    );
    public
}

const PUBLIC_MOTHER_FIELDS: &[&str] = &[
    "authorizationResult",
    "id",
    "email",
    "name",
    "accountId",
    "chatgptUserId",
    "clientId",
    "organizationId",
    "team",
    "teamName",
    "displayName",
    "rotationMode",
    "inviteSeatType",
    "primaryOwnerEmail",
    "seats",
    "used",
    "members",
    "subscription",
    "seatSnapshot",
    "expiresAt",
    "subscriptionExpiresAt",
    "concurrency",
    "priority",
    "rateMultiplier",
    "autoPauseOnExpired",
    "quotaSnapshot",
    "quota5h",
    "quota7d",
    "quota5hResetAfterSeconds",
    "quota7dResetAfterSeconds",
    "quota5hResetAt",
    "quota7dResetAt",
    "quotaUpdatedAt",
    "lastQuotaCheckAt",
    "status",
    "accountStatus",
    "managementStatus",
    "banStatus",
    "bannedAt",
    "banConfirmedAt",
    "banReason",
    "banEvidence",
    "banSignal",
    "recoveryBlocked",
    "lastProbe",
    "lastCheck",
    "lastWorkspaceSyncAt",
    "lastSuccessfulMembersSyncAt",
    "lastMembersProbe",
    "lastSubscriptionProbe",
    "lastTeamSetup",
    "lastManagerRecoveryAttemptAt",
    "lastManagerRecovery",
    "rotationProgress",
    "lastTransfer",
    "createdAt",
    "updatedAt",
    "planType",
];

fn public_owner_accounts(mother: &Value) -> Vec<Value> {
    json::arr(mother, "ownerAccounts")
        .iter()
        .filter(|owner| owner.is_object())
        .map(|owner| {
            let access_token = json::truthy(json::at(owner, "accessToken"));
            json!({
                "email": json::text(owner, "email"),
                "name": json::text(owner, "name"),
                "userId": truthy_or_null(owner, "chatgptUserId"),
                "token": if access_token { preview(&json::text(owner, "accessToken")) } else { String::new() },
                "hasAccessToken": access_token,
                "tokenScope": "team",
                "credentialsStatus": {
                    "hasPassword": json::truthy(json::at(owner, "password")),
                    "hasTotp": json::truthy(json::at(owner, "totp")),
                    "hasAccessToken": access_token,
                    "hasRefreshToken": json::truthy(json::at(owner, "refreshToken")),
                },
            })
        })
        .collect()
}

pub(crate) fn public_mother(st: &State, mother: &Value) -> Value {
    let mut public = json!({});
    copy_fields(mother, &mut public, PUBLIC_MOTHER_FIELDS);
    project_public_fields(
        &mut public,
        &[
            "subscription",
            "seatSnapshot",
            "members",
            "quotaSnapshot",
            "banEvidence",
            "banSignal",
            "lastProbe",
            "lastMembersProbe",
            "lastSubscriptionProbe",
            "lastTeamSetup",
            "lastManagerRecovery",
            "rotationProgress",
            "lastTransfer",
        ],
    );
    if let Some(text) = public
        .get("banReason")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        json::set(&mut public, "banReason", json!(rs::redact_message(&text)));
    }
    let reservations = seat_claim_reservations(st, mother);
    let seat_claims_count = json::int(&reservations, "default")
        .unwrap_or(0)
        .saturating_add(json::int(&reservations, "prolite").unwrap_or(0));
    let access_token = json::truthy(json::at(mother, "accessToken"));
    let token_string = json::s(mother, "token");
    let token_ready = !token_string.is_empty() && !token_string.starts_with('待');
    json::set(
        &mut public,
        "rotationMode",
        json!(if json::text(mother, "rotationMode") == "rotating" {
            "rotating"
        } else {
            "fixed"
        }),
    );
    json::set(
        &mut public,
        "rotationEnabled",
        json!(policy::normalize_team_rotation_enabled(
            json::at(mother, "rotationEnabled"),
            true
        )),
    );
    json::set(
        &mut public,
        "inviteSeatType",
        json!(policy::normalize_invite_seat_type(
            json::at(mother, "inviteSeatType"),
            "auto"
        )),
    );
    json::set(&mut public, "seatClaimsCount", json!(seat_claims_count));
    json::set(
        &mut public,
        "dailyRotationLimit",
        json!(normalize_daily_rotation_limit(
            json::at(mother, "dailyRotationLimit"),
            3
        )),
    );
    json::set(
        &mut public,
        "dailyRotationUsage",
        daily_rotation_budget(mother),
    );
    json::set(
        &mut public,
        "ownerAccounts",
        json!(public_owner_accounts(mother)),
    );
    json::set(&mut public, "token", json!(safe_token(mother)));
    json::set(
        &mut public,
        "hasAccessToken",
        json!(access_token || token_ready),
    );
    json::set(&mut public, "credentialsStatus", credentials_status(mother));
    json::set(&mut public, "tokenScope", json!("team"));
    json::set(
        &mut public,
        "gateway",
        public_gateway(json::at(mother, "gateway")),
    );
    public
}

pub(crate) fn public_team_owner_record(mother: &Value, email: &str) -> Option<Value> {
    let target = json::lower(email);
    if target.is_empty() {
        return None;
    }
    let mut owners = std::iter::once(mother).chain(json::arr(mother, "ownerAccounts").iter());
    let owner = owners.find(|owner| json::lower_at(owner, "email") == target)?;
    let access_token = json::truthy(json::at(owner, "accessToken"));
    Some(json!({
        "name": first_truthy_text(owner, &["name", "email"], email),
        "token": if access_token { preview(&json::text(owner, "accessToken")) } else { String::new() },
        "hasAccessToken": access_token,
        "tokenScope": "team",
        "credentialsStatus": {
            "hasPassword": json::truthy(json::at(owner, "password")),
            "hasTotp": json::truthy(json::at(owner, "totp")) || json::truthy(json::at(owner, "secret")),
            "hasAccessToken": access_token,
            "hasRefreshToken": json::truthy(json::at(owner, "refreshToken")),
        },
    }))
}

fn meaningful_value(value: &Value) -> bool {
    !value.is_null() && value.as_str() != Some("")
}

fn add_member_identity(keys: &mut HashSet<String>, value: &Value) {
    let normalized = json::lower(&json::text_of(value));
    if normalized.is_empty() {
        return;
    }
    keys.insert(format!("member:{normalized}"));
    if let Some((member_id, _)) = normalized.split_once("__")
        && !member_id.is_empty()
    {
        keys.insert(format!("member:{member_id}"));
    }
}

fn add_account_user_identity(keys: &mut HashSet<String>, value: &Value) {
    let normalized = json::lower(&json::text_of(value));
    if normalized.is_empty() {
        return;
    }
    keys.insert(format!("account-user:{normalized}"));
    if let Some((member_id, _)) = normalized.split_once("__")
        && !member_id.is_empty()
    {
        keys.insert(format!("member:{member_id}"));
    }
}

fn record_identity_keys(record: &Value, is_child: bool) -> HashSet<String> {
    let mut keys = HashSet::new();
    let snapshot = if is_child {
        json::at(record, "memberSnapshot")
    } else {
        &Value::Null
    };
    for email in [
        json::at(record, "email"),
        json::at(record, "verifiedEmail"),
        json::at(record, "verified_email"),
        json::at(snapshot, "email"),
        json::at(snapshot, "verifiedEmail"),
        json::at(snapshot, "verified_email"),
    ] {
        let normalized = json::lower(&json::text_of(email));
        if !normalized.is_empty() {
            keys.insert(format!("email:{normalized}"));
        }
    }
    let member_ids = if is_child {
        vec![
            json::at(record, "memberId"),
            json::at(record, "member_id"),
            json::at(record, "chatgptUserId"),
            json::at(snapshot, "id"),
            json::at(snapshot, "memberId"),
            json::at(snapshot, "member_id"),
        ]
    } else {
        vec![
            json::at(record, "id"),
            json::at(record, "memberId"),
            json::at(record, "member_id"),
            json::at(record, "userId"),
            json::at(record, "chatgptUserId"),
        ]
    };
    for member_id in member_ids {
        add_member_identity(&mut keys, member_id);
    }
    for account_user_id in [
        json::at(record, "accountUserId"),
        json::at(record, "account_user_id"),
        json::at(snapshot, "accountUserId"),
        json::at(snapshot, "account_user_id"),
    ] {
        add_account_user_identity(&mut keys, account_user_id);
    }
    keys
}

fn identities_overlap(left: &HashSet<String>, right: &HashSet<String>) -> bool {
    left.iter().any(|key| right.contains(key))
}

fn role_is_owner(member: &Value) -> bool {
    policy::is_owner_role(json::at(member, "role"))
}

fn member_score(member: &Value) -> i32 {
    let mut score = 0;
    for key in [
        "id",
        "accountUserId",
        "account_user_id",
        "email",
        "name",
        "role",
        "seatType",
        "seat_type",
        "createdTime",
        "created_time",
    ] {
        if member.get(key).is_some_and(meaningful_value) {
            score += 1;
        }
    }
    if !json::truthy(json::at(member, "deactivatedTime"))
        && !json::truthy(json::at(member, "deactivated_time"))
    {
        score += 10;
    }
    score
}

fn merge_member_snapshots(members: &[Value]) -> Option<Value> {
    let source = members
        .iter()
        .filter(|member| member.is_object())
        .collect::<Vec<_>>();
    let preferred = source.iter().copied().reduce(|best, member| {
        if member_score(member) > member_score(best) {
            member
        } else {
            best
        }
    })?;
    let mut merged = Map::new();
    for member in &source {
        if let Some(object) = member.as_object() {
            for (key, value) in object {
                if meaningful_value(value) && !merged.get(key).is_some_and(meaningful_value) {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
    }
    if let Some(object) = preferred.as_object() {
        for (key, value) in object {
            if meaningful_value(value) {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(role) = source
        .iter()
        .find(|member| role_is_owner(member))
        .and_then(|member| member.get("role"))
    {
        merged.insert("role".to_owned(), role.clone());
    }
    let seat_type = preferred
        .get("seatType")
        .filter(|value| meaningful_value(value))
        .or_else(|| {
            preferred
                .get("seat_type")
                .filter(|value| meaningful_value(value))
        })
        .or_else(|| {
            source.iter().find_map(|member| {
                member
                    .get("seatType")
                    .filter(|value| meaningful_value(value))
            })
        })
        .or_else(|| {
            source.iter().find_map(|member| {
                member
                    .get("seat_type")
                    .filter(|value| meaningful_value(value))
            })
        });
    if let Some(seat_type) = seat_type {
        merged.insert("seatType".to_owned(), seat_type.clone());
    }
    let created_times = source
        .iter()
        .filter_map(|member| {
            let value = first_truthy_text(member, &["createdTime", "created_time", "joinedAt"], "");
            (!value.is_empty()).then_some(value)
        })
        .collect::<Vec<_>>();
    if let Some(earliest) = created_times
        .iter()
        .filter(|value| json::parse_ms(value).is_some())
        .min_by_key(|value| json::parse_ms(value).unwrap_or(i64::MAX))
    {
        merged.insert("createdTime".to_owned(), json!(earliest));
    } else if let Some(first) = created_times.first() {
        merged.insert("createdTime".to_owned(), json!(first));
    }
    if source.iter().any(|member| {
        !json::truthy(json::at(member, "deactivatedTime"))
            && !json::truthy(json::at(member, "deactivated_time"))
    }) {
        merged.insert("deactivatedTime".to_owned(), Value::Null);
        merged.remove("deactivated_time");
    }
    Some(Value::Object(merged))
}

fn child_score(child: &Value) -> i32 {
    let mut score = 0;
    if json::truthy(json::at(child, "memberId")) || json::truthy(json::at(child, "member_id")) {
        score += 20;
    }
    if json::truthy(json::at(child, "accountUserId"))
        || json::truthy(json::at(child, "account_user_id"))
    {
        score += 20;
    }
    if json::truthy(json::at(child, "quotaSnapshot")) {
        score += 20;
    }
    for key in ["quota5h", "quota7d"] {
        if json::at(child, key).is_null() || json::at(child, key).as_str() == Some("") {
            continue;
        }
        if json::num(child, key).is_some() {
            score += 8;
        }
    }
    if json::truthy(json::at(child, "credentialsStatus")) {
        score += 8;
    }
    if json::truthy(json::at(child, "hasAccessToken")) || json::truthy(json::at(child, "token")) {
        score += 4;
    }
    if json::truthy(json::at(child, "status")) {
        score += 2;
    }
    score
}

fn child_freshness(child: &Value) -> i64 {
    for key in [
        "lastQuotaCheckAt",
        "quotaUpdatedAt",
        "updatedAt",
        "importedAt",
    ] {
        if let Some(parsed) = json::parse_ms(&truthy_text(child, key)) {
            return parsed;
        }
    }
    0
}

fn preferred_child(children: &[Value]) -> Option<Value> {
    let mut best: Option<&Value> = None;
    for child in children.iter().filter(|child| child.is_object()) {
        match best {
            None => best = Some(child),
            Some(current) => {
                let score = child_score(child);
                let current_score = child_score(current);
                if score > current_score
                    || (score == current_score && child_freshness(child) > child_freshness(current))
                {
                    best = Some(child);
                }
            }
        }
    }
    best.cloned()
}

#[derive(Clone)]
struct AccountGroup {
    keys: HashSet<String>,
    members: Vec<Value>,
    children: Vec<Value>,
}

fn add_group_record(groups: &mut Vec<AccountGroup>, is_child: bool, record: &Value) {
    if !record.is_object() {
        return;
    }
    let keys = record_identity_keys(record, is_child);
    let matching = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| identities_overlap(&group.keys, &keys))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let Some(first) = matching.first().copied() else {
        let group = AccountGroup {
            keys,
            members: if is_child {
                Vec::new()
            } else {
                vec![record.clone()]
            },
            children: if is_child {
                vec![record.clone()]
            } else {
                Vec::new()
            },
        };
        groups.push(group);
        return;
    };
    if let Some(target) = groups.get_mut(first) {
        target.keys.extend(keys);
        if is_child {
            target.children.push(record.clone());
        } else {
            target.members.push(record.clone());
        }
    }
    for index in matching.iter().skip(1).rev().copied() {
        let other = groups.get(index).cloned();
        if let Some(other) = other
            && let Some(target) = groups.get_mut(first)
        {
            target.keys.extend(other.keys);
            target.members.extend(other.members);
            target.children.extend(other.children);
        }
    }
    for index in matching.iter().skip(1).rev().copied() {
        if index < groups.len() {
            groups.remove(index);
        }
    }
}

fn group_team_accounts(members: &[Value], children: &[Value]) -> Vec<(Value, Option<Value>)> {
    let mut groups = Vec::new();
    for member in members {
        add_group_record(&mut groups, false, member);
    }
    for child in children {
        add_group_record(&mut groups, true, child);
    }
    groups
        .into_iter()
        .filter_map(|group| {
            let member = merge_member_snapshots(&group.members)?;
            Some((member, preferred_child(&group.children)))
        })
        .collect()
}

fn first_text_from_values<'a>(
    values: impl IntoIterator<Item = Option<&'a str>>,
    fallback: &str,
) -> String {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

fn member_credentials_status(source: &Value, include_refresh: bool, include_secret: bool) -> Value {
    let has_access_token = json::truthy(json::at(source, "accessToken"));
    let has_totp = json::truthy(json::at(source, "totp"))
        || (include_secret && json::truthy(json::at(source, "secret")));
    if include_refresh {
        json!({
            "hasPassword": json::truthy(json::at(source, "password")),
            "hasTotp": has_totp,
            "hasAccessToken": has_access_token,
            "hasRefreshToken": json::truthy(json::at(source, "refreshToken")),
        })
    } else {
        json!({
            "hasPassword": json::truthy(json::at(source, "password")),
            "hasTotp": has_totp,
            "hasAccessToken": has_access_token,
        })
    }
}

fn seat_number(mother: &Value, snapshot: &Value, key: &str, snapshot_key: &str) -> Option<f64> {
    let value = json::at(mother, key);
    if value.is_null() || value.as_str() == Some("") {
        json::num(snapshot, snapshot_key)
    } else {
        json::num_of(value)
    }
}

pub(crate) fn public_team(st: &State, mother: &Value) -> Value {
    let team_id = canonical_team_id(mother);
    let display_name = team_display_name(mother);
    let primary_owner_email = first_truthy_text(mother, &["primaryOwnerEmail", "email"], "");
    let snapshot = if json::truthy(json::at(mother, "seatSnapshot")) {
        json::at(mother, "seatSnapshot").clone()
    } else if json::truthy(json::at(mother, "subscription")) {
        json::at(mother, "subscription").clone()
    } else {
        Value::Null
    };
    let seats_entitled = seat_number(mother, &snapshot, "seats", "seatsEntitled");
    let seats_in_use = seat_number(mother, &snapshot, "used", "seatsInUse");
    let children = st
        .children
        .iter()
        .filter(|child| is_child_member_of_team(child, &team_id))
        .cloned()
        .collect::<Vec<_>>();
    let reservations = seat_claim_reservations(st, mother);
    let reserved_seats = json::int(&reservations, "default")
        .unwrap_or(0)
        .saturating_add(json::int(&reservations, "prolite").unwrap_or(0));
    let roster = json::at(mother, "officialRoster");
    let verified =
        roster.is_object() && json::s(roster, "workspace") == json::s(mother, "accountId");
    let source = if verified {
        roster
    } else if roster.is_null()
        && (json::truthy(json::at(mother, "lastSuccessfulMembersSyncAt"))
            || json::ok(json::at(mother, "lastMembersProbe")))
    {
        mother
    } else {
        &Value::Null
    };
    let active_members = json::arr(source, "members")
        .iter()
        .filter(|member| team_member_is_active(member))
        .cloned()
        .collect::<Vec<_>>();
    let groups = group_team_accounts(&active_members, &children);
    let mut current_accounts = Vec::new();
    for (member, child) in groups {
        if let Some(child) = child {
            let member_snapshot = member;
            let owner = role_is_owner(&member_snapshot);
            let child_projection = public_child(&child, Some(&team_id));
            let owner_projection = owner
                .then(|| public_team_owner_record(mother, &json::text(&child, "email")))
                .flatten();
            let mut account = child_projection.clone();
            if let Some(owner_projection) = owner_projection.as_ref().and_then(Value::as_object) {
                let target = json::object_of(&mut account);
                for (key, value) in owner_projection {
                    target.insert(key.clone(), value.clone());
                }
            }
            let email = json::text(&member_snapshot, "email");
            let owner_name = owner_projection
                .as_ref()
                .and_then(|owner| owner.get("name"))
                .and_then(Value::as_str);
            let name = first_text_from_values(
                [
                    child_projection.get("name").and_then(Value::as_str),
                    member_snapshot.get("name").and_then(Value::as_str),
                    owner_name,
                ],
                "",
            );
            let member_id = truthy_or_null(&member_snapshot, "id");
            let account_user_id = truthy_or_null(&member_snapshot, "accountUserId");
            let role = truthy_or_null(&member_snapshot, "role");
            let seat_type = truthy_or_null(&member_snapshot, "seatType");
            let joined_at = truthy_or_null(&member_snapshot, "createdTime");
            let credentials = if json::truthy(json::at(&child_projection, "credentialsStatus")) {
                json::at(&child_projection, "credentialsStatus").clone()
            } else {
                owner_projection
                    .as_ref()
                    .map(|owner| non_null_field(owner, "credentialsStatus"))
                    .unwrap_or(Value::Null)
            };
            json::set(
                &mut account,
                "id",
                json::at(&child_projection, "id").clone(),
            );
            json::set(&mut account, "email", json!(email));
            json::set(&mut account, "name", json!(name));
            json::set(&mut account, "memberId", member_id);
            json::set(&mut account, "accountUserId", account_user_id);
            json::set(
                &mut account,
                "quota5h",
                json::at(&child_projection, "quota5h").clone(),
            );
            json::set(
                &mut account,
                "quota7d",
                json::at(&child_projection, "quota7d").clone(),
            );
            json::set(
                &mut account,
                "quotaSnapshot",
                json::at(&child_projection, "quotaSnapshot").clone(),
            );
            json::set(&mut account, "credentialsStatus", credentials);
            json::set(
                &mut account,
                "accountType",
                json!(if owner { "team-owner" } else { "team-member" }),
            );
            json::set(&mut account, "role", role);
            json::set(&mut account, "seatType", seat_type);
            json::set(&mut account, "joinedAt", joined_at);
            current_accounts.push(account);
        } else {
            let is_owner = role_is_owner(&member);
            let owner_projection = is_owner
                .then(|| public_team_owner_record(mother, &json::text(&member, "email")))
                .flatten();
            let id = if json::truthy(json::at(&member, "id")) {
                json::at(&member, "id").clone()
            } else if json::truthy(json::at(&member, "accountUserId")) {
                json::at(&member, "accountUserId").clone()
            } else {
                json!(format!("member_{}", current_accounts.len()))
            };
            let member_id = if json::truthy(json::at(&member, "id")) {
                json::at(&member, "id").clone()
            } else {
                Value::Null
            };
            let account_user_id = if json::truthy(json::at(&member, "accountUserId")) {
                json::at(&member, "accountUserId").clone()
            } else if json::truthy(json::at(&member, "account_user_id")) {
                json::at(&member, "account_user_id").clone()
            } else {
                Value::Null
            };
            let credentials_status =
                if json::lower_at(&member, "email") == json::lower_at(mother, "email") {
                    member_credentials_status(mother, false, true)
                } else {
                    Value::Null
                };
            let mut account = json!({
                "id": id,
                "memberId": member_id,
                "accountUserId": account_user_id,
                "email": json::text(&member, "email"),
                "name": json::text(&member, "name"),
                "accountType": if is_owner { "team-owner" } else { "team-member" },
                "role": truthy_or_null(&member, "role"),
                "seatType": truthy_or_null(&member, "seatType"),
                "status": if json::truthy(json::at(&member, "deactivatedTime")) { "inactive" } else { "active" },
                "quota5h": null,
                "quota7d": null,
                "credentialsStatus": credentials_status,
                "joinedTeams": [{
                    "team": team_id,
                    "status": "active",
                    "joinedAt": truthy_or_null(&member, "createdTime"),
                }],
            });
            if let Some(owner_projection) = owner_projection.as_ref().and_then(Value::as_object) {
                let target = json::object_of(&mut account);
                for (key, value) in owner_projection {
                    target.insert(key.clone(), value.clone());
                }
            }
            json::set(
                &mut account,
                "joinedAt",
                truthy_or_null(&member, "createdTime"),
            );
            json::set(&mut account, "credentialsStatus", credentials_status);
            current_accounts.push(account);
        }
    }
    for account in &mut current_accounts {
        let email = json::lower_at(account, "email");
        if !email.is_empty() && email == json::lower_at(mother, "email") {
            json::set(
                account,
                "gateway",
                public_gateway(json::at(mother, "gateway")),
            );
        } else if verified && !json::at(account, "gateway").is_object() {
            json::set(
                account,
                "gateway",
                public_gateway(json::at(json::at(mother, "rosterGateways"), &email)),
            );
        }
    }
    let mut seen = current_accounts
        .iter()
        .map(|a| json::lower_at(a, "email"))
        .collect::<HashSet<_>>();
    for invite in json::arr(source, "invitations") {
        let email = json::lower_at(invite, "email");
        if !email.is_empty() && seen.insert(email.clone()) {
            current_accounts.push(json!({"id":format!("invite_{email}"),"email":email,"status":"invite_pending","inviteId":truthy_or_null(invite,"inviteId")}));
        }
    }
    let primary_owner = current_accounts
        .iter()
        .find(|account| json::lower_at(account, "email") == json::lower(&primary_owner_email))
        .or_else(|| {
            current_accounts
                .iter()
                .find(|account| json::s(account, "accountType") == "team-owner")
        });
    let owners = current_accounts
        .iter()
        .filter(|account| json::s(account, "accountType") == "team-owner")
        .map(|account| {
            json!({
                "email": json::text(account, "email"),
                "name": json::text(account, "name"),
                "userId": truthy_or_null(account, "id"),
            })
        })
        .collect::<Vec<_>>();
    let open = seats_in_use
        .zip(seats_entitled)
        .map(|(used, entitled)| (entitled - used).max(0.0));
    let seats = json!({
        "used": seats_in_use,
        "entitled": seats_entitled,
        "open": open,
        "reserved": reserved_seats,
    });
    let rotation_progress = public_metadata(&truthy_or_null(mother, "rotationProgress"));
    json!({
        "id": json::at(mother, "id").clone(),
        "teamId": team_id,
        "name": display_name,
        "displayName": display_name,
        "rotationMode": if json::text(mother, "rotationMode") == "rotating" { "rotating" } else { "fixed" },
        "rotationEnabled": policy::normalize_team_rotation_enabled(json::at(mother, "rotationEnabled"), true),
        "inviteSeatType": policy::normalize_invite_seat_type(json::at(mother, "inviteSeatType"), "auto"),
        "dailyRotationLimit": normalize_daily_rotation_limit(json::at(mother, "dailyRotationLimit"), 3),
        "dailyRotationUsage": daily_rotation_budget(mother),
        "owner": {
            "email": primary_owner.map(|owner| json::text(owner, "email")).filter(|value| !value.is_empty()).unwrap_or_else(|| json::text(mother, "email")),
            "name": primary_owner.map(|owner| json::text(owner, "name")).filter(|value| !value.is_empty()).unwrap_or_else(|| json::text(mother, "name")),
            "userId": primary_owner.and_then(|owner| owner.get("id")).filter(|value| json::truthy(value)).cloned().or_else(|| {
                let value = json::at(mother, "chatgptUserId");
                json::truthy(value).then(|| value.clone())
            }).unwrap_or(Value::Null),
        },
        "primaryOwnerEmail": primary_owner_email,
        "owners": owners,
        "seats": seats,
        "status": first_truthy_text(mother, &["status"], "unconfigured"),
        "lastCheck": truthy_or_null(mother, "lastCheck"),
        "lastSync": if verified && !json::s(roster,"at").is_empty() {
            truthy_or_null(roster,"at")
        } else if verified || source.is_object() {
            truthy_or_null(mother,"lastSuccessfulMembersSyncAt")
        } else { Value::Null },
        "rosterVerified": verified,
        "rotationProgress": rotation_progress,
        "currentAccounts": current_accounts,
    })
}

const PUBLIC_HISTORY_FIELDS: &[&str] = &[
    "id", "time", "action", "detail", "result", "summary", "promoted", "failed", "skipped", "flow",
];

pub(crate) fn public_history(st: &State) -> Vec<Value> {
    st.history
        .iter()
        .filter(|item| item.is_object())
        .map(|item| {
            let mut public = json!({});
            copy_fields(item, &mut public, PUBLIC_HISTORY_FIELDS);
            let mut detail = json::text(item, "detail");
            for mother in &st.mothers {
                let team_id = canonical_team_id(mother);
                if !team_id.is_empty() {
                    detail = detail.replace(&team_id, &team_display_name(mother));
                }
            }
            json::set(&mut public, "detail", json!(rs::redact_message(&detail)));
            project_public_fields(
                &mut public,
                &["summary", "promoted", "failed", "skipped", "flow"],
            );
            public
        })
        .collect()
}

// 从已脱敏的发布快照挑选列表字段，避免复制全部子号与历史记录
pub(crate) fn team_overview(snapshot: &Value, detail_id: Option<&str>) -> Value {
    let mut view = json!({"children":[],"teams":[],"mothers":[]});
    copy_fields(
        snapshot,
        &mut view,
        &["updatedAt", "version", "storageError"],
    );
    json::set(
        &mut view,
        "settings",
        json!({"gateway":json::at(json::at(snapshot,"settings"),"gateway")}),
    );
    let mut selected = HashSet::new();
    for team in json::arr(snapshot, "teams") {
        let mut row = json!({});
        copy_fields(
            team,
            &mut row,
            &[
                "id",
                "teamId",
                "name",
                "displayName",
                "rotationMode",
                "rotationEnabled",
                "inviteSeatType",
                "dailyRotationLimit",
                "dailyRotationUsage",
                "primaryOwnerEmail",
                "seats",
                "status",
                "lastCheck",
                "lastSync",
                "rosterVerified",
            ],
        );
        let mut progress = json!({});
        copy_fields(
            json::at(team, "rotationProgress"),
            &mut progress,
            &["status", "message", "startedAt", "updatedAt", "endedAt"],
        );
        if !json::object_of(&mut progress).is_empty() {
            json::set(&mut row, "rotationProgress", progress);
        }
        let members = json::arr(team, "currentAccounts");
        let emails: Vec<_> = members
            .iter()
            .map(|member| json::lower_at(member, "email"))
            .filter(|email| !email.is_empty())
            .collect();
        let mut owners: Vec<Value> = json::arr(team, "owners")
            .iter()
            .chain(members.iter().filter(|member| {
                role_is_owner(member) || json::s(member, "accountType") == "team-owner"
            }))
            .map(|owner| json!({"email":json::at(owner,"email")}))
            .collect();
        let mut seen = HashSet::new();
        owners.retain(|owner| seen.insert(json::lower_at(owner, "email")));
        json::set(&mut row, "owners", Value::Array(owners));
        json::set(
            &mut row,
            "owner",
            json!({"email":json::at(json::at(team,"owner"),"email")}),
        );
        json::set(&mut row, "memberEmails", json!(emails));
        if detail_id.is_some_and(|id| !id.is_empty() && id == json::s(team, "id")) {
            selected.extend(emails);
            json::set(&mut row, "currentAccounts", Value::Array(members.to_vec()));
        } else {
            // 只供网关合并实时封禁结论，响应前折叠为计数
            let facts = members
                .iter()
                .map(|member| {
                    let mut fact = json!({});
                    copy_fields(
                        member,
                        &mut fact,
                        &[
                            "email",
                            "status",
                            "banStatus",
                            "authorizationResult",
                            "banConfirmedAt",
                            "bannedAt",
                        ],
                    );
                    fact
                })
                .collect();
            json::set(&mut row, "_memberFacts", Value::Array(facts));
        }
        json::array_at(&mut view, "teams").push(row);
    }
    for mother in json::arr(snapshot, "mothers") {
        let mut row = json!({});
        copy_fields(
            mother,
            &mut row,
            &[
                "id",
                "email",
                "name",
                "accountId",
                "team",
                "teamName",
                "displayName",
                "rotationMode",
                "rotationEnabled",
                "inviteSeatType",
                "dailyRotationLimit",
                "primaryOwnerEmail",
                "status",
                "accountStatus",
                "managementStatus",
                "authorizationResult",
                "banStatus",
                "banReason",
                "banEvidence",
                "bannedAt",
                "banConfirmedAt",
                "recoveryBlocked",
                "lastCheck",
                "lastWorkspaceSyncAt",
                "lastSuccessfulMembersSyncAt",
                "lastMembersProbe",
                "lastSubscriptionProbe",
                "lastTeamSetup",
                "credentialsStatus",
            ],
        );
        json::array_at(&mut view, "mothers").push(row);
    }
    if !selected.is_empty() {
        for child in json::arr(snapshot, "children") {
            if selected.contains(&json::lower_at(child, "email")) {
                let mut row = json!({});
                copy_fields(
                    child,
                    &mut row,
                    &[
                        "id",
                        "email",
                        "name",
                        "joinedTeams",
                        "gatewayRelease",
                        "authorizationResult",
                        "status",
                        "banStatus",
                        "banReason",
                        "banEvidence",
                        "bannedAt",
                        "banConfirmedAt",
                    ],
                );
                json::array_at(&mut view, "children").push(row);
            }
        }
    }
    view
}

pub(crate) fn public_state(st: &State) -> Value {
    let safe_settings = normalize_settings(&st.settings);
    let teams = st
        .mothers
        .iter()
        .map(|mother| public_team(st, mother))
        .collect::<Vec<_>>();
    let mothers = st
        .mothers
        .iter()
        .map(|mother| public_mother(st, mother))
        .collect::<Vec<_>>();
    let children = st
        .children
        .iter()
        .filter(|child| json::at(child, "transferTransient").as_bool() != Some(true))
        .map(|child| public_child(child, None))
        .collect::<Vec<_>>();
    let updated_at = non_null_field(&st.meta, "updatedAt");
    json!({
        "version": 1,
        "settings": safe_settings,
        "gateway": gateway::pool_counts(st),
        "teams": teams,
        "mothers": mothers,
        "children": children,
        "history": public_history(st),
        "updatedAt": updated_at,
    })
}

pub(crate) fn find_mother<'a>(st: &'a State, id: &str) -> Option<&'a Value> {
    st.mothers.iter().find(|mother| json::s(mother, "id") == id)
}

pub(crate) fn find_child<'a>(st: &'a State, id: &str) -> Option<&'a Value> {
    st.children.iter().find(|child| json::s(child, "id") == id)
}

pub(crate) fn configured_team_id(mother: &Value) -> String {
    let account_id = json::text(mother, "accountId");
    if !account_id.is_empty() {
        return account_id;
    }
    let team = json::text(mother, "team");
    if !team.is_empty() && team != json::text(mother, "id") {
        team
    } else {
        String::new()
    }
}

pub(crate) fn canonical_team_id(mother: &Value) -> String {
    let configured = configured_team_id(mother);
    if !configured.is_empty() {
        configured
    } else {
        json::text(mother, "id")
    }
}

pub(crate) fn team_display_name(mother: &Value) -> String {
    let explicit = first_truthy_text(mother, &["teamName", "displayName"], "");
    if !explicit.is_empty() {
        explicit
    } else if json::truthy(json::at(mother, "accountId")) {
        "未命名 Team".to_owned()
    } else {
        "待识别 Team".to_owned()
    }
}

pub(crate) fn primary_owner_record(mother: &Value) -> &Value {
    let primary_email = json::lower(&first_truthy_text(
        mother,
        &["primaryOwnerEmail", "email"],
        "",
    ));
    if json::lower_at(mother, "email") == primary_email {
        return mother;
    }
    json::arr(mother, "ownerAccounts")
        .iter()
        .find(|owner| json::lower_at(owner, "email") == primary_email)
        .unwrap_or(mother)
}

pub(crate) fn promote_primary_owner(mother: &mut Value) {
    let primary_email = json::lower(&first_truthy_text(
        mother,
        &["primaryOwnerEmail", "email"],
        "",
    ));
    if json::lower_at(mother, "email") == primary_email {
        return;
    }
    let owner = json::arr(mother, "ownerAccounts")
        .iter()
        .find(|owner| json::lower_at(owner, "email") == primary_email)
        .cloned();
    let Some(owner) = owner else {
        return;
    };
    let Some(owner) = owner.as_object() else {
        return;
    };
    for key in [
        "email",
        "password",
        "totp",
        "accessToken",
        "refreshToken",
        "chatgptUserId",
        "clientId",
        "idToken",
        "organizationId",
        "modelMapping",
        "expiresAt",
        "subscriptionExpiresAt",
        "quotaSnapshot",
        "quota5h",
        "quota7d",
        "quota5hResetAfterSeconds",
        "quota7dResetAfterSeconds",
        "quota5hResetAt",
        "quota7dResetAt",
        "quotaUpdatedAt",
    ] {
        let Some(value) = owner.get(key) else {
            continue;
        };
        if value.is_null() || value.as_str() == Some("") {
            continue;
        }
        json::set(mother, key, value.clone());
    }
}
