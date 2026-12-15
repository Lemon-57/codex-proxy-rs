//! 席位、加入、所有者、成员关系、轮转与转移的纯策略函数
//!
//! 对应原实现（`team-rotation`）：
//! - `server/seat-policy.mjs`：
//!   `INVITE_SEAT_TYPES`、`SEAT_CLAIM_TTL_MS`、`SEAT_CLAIM_ACCEPTED_TTL_MS`、
//!   `normalizeInviteSeatType`、`normalizeSeatType`、`seatClaimExpiresAt`、
//!   `isSeatClaimExpired`、`reconcileAcceptedSeatUsage`、`reconcileMemberSeatUsage`、
//!   `seatCapacityByType`、`selectInviteSeatType`、`inviteApprovalPayloads`、
//!   `shouldRetainSeatClaim`
//! - `server/join-policy.mjs`：
//!   `emailDomain`、`observedSeatType`、`inviteSeatAssignmentPayload`、`invitationError`
//!   （申请模式的 `canJoinByEmailDomain`、`isRequestDomainIneligible` 不搬）
//! - `server/owner-policy.mjs`：
//!   `isOwnerRole`、`memberIsActive`、`childOwnerMembers`、`hasAdditionalChildOwner`、
//!   `selectFirstChildOwner`
//! - `server/team-membership-policy.mjs`：`crossWorkspaceMembershipConflict`
//! - `server/team-rotation-policy.mjs`：
//!   `normalizeTeamRotationEnabled`、`teamParticipatesInRotation`、`automaticRotationTeams`
//! - `server/team-role.mjs`：`selectPromotionTargets`
//! - `server/team-manager-recovery.mjs`：`managerLoginCooldown`
//! - `server/team-transfer.mjs`：
//!   `hasActiveTeamMembership`、`teamManagementIdentities`、`transferCredentialReady`、
//!   `transferableFreeAccounts`、`selectImageGroup`、`publicTransferCandidate`
//! - `shared/team-health.mjs`：`isChallenge`、`quotaHealth`、`managementHealth`

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

// 保留 `serde_json::json!` 宏的同时，用 `json::*` 调用本 crate 的 JSON 助手。
mod json {
    pub(crate) use crate::json::*;
}

static NULL: Value = Value::Null;

pub(crate) const INVITE_SEAT_TYPES: [&str; 4] = ["auto", "default", "prolite", "usage_based"];
pub(crate) const SEAT_CLAIM_TTL_MS: i64 = 30 * 60 * 1000;
pub(crate) const SEAT_CLAIM_ACCEPTED_TTL_MS: i64 = 2 * 60 * 60 * 1000;

/// `String(value || '')`，非标量值只在这个模块里做防御性处理。
fn js_text(value: &Value) -> String {
    if !json::truthy(value) {
        return String::new();
    }
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
        Value::Null => String::new(),
    }
}

/// `String(value || '').trim().toLowerCase()`。
fn normalized(value: &Value) -> String {
    js_text(value).trim().to_lowercase()
}

fn first_truthy<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        let item = json::at(value, key);
        if json::truthy(item) {
            return Some(item);
        }
    }
    None
}

fn first_non_null<'a>(value: &'a Value, keys: &[&str]) -> &'a Value {
    for key in keys {
        let item = json::at(value, key);
        if !item.is_null() {
            return item;
        }
    }
    &NULL
}

/// 原 `finiteNumber`：`null`、`''`、非数字和 NaN 为 None，其余有限数为 Some。
fn finite_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => None,
        Value::Number(number) => number.as_f64().filter(|number| number.is_finite()),
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::String(text) => {
            if text.is_empty() {
                return None;
            }
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Some(0.0);
            }
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
        }
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn whole_seat_count(value: &Value, round_up: bool) -> Option<f64> {
    let number = finite_number(value)?;
    if number < 0.0 {
        return None;
    }
    Some(if round_up {
        number.ceil()
    } else {
        number.floor()
    })
}

fn reserved_seat_count(reservations: &Value) -> Option<f64> {
    if !json::truthy(reservations) {
        return Some(0.0);
    }
    let values: Vec<&Value> = match reservations {
        Value::Object(object) => object.values().collect(),
        Value::Array(items) => items.iter().collect(),
        _ => return Some(0.0),
    };
    let mut total = 0.0;
    for value in values {
        total += whole_seat_count(value, true)?;
    }
    Some(total)
}

fn total_seat_remaining(snapshot: &Value, reservations: &Value) -> Option<f64> {
    let entitled = whole_seat_count(
        first_non_null(snapshot, &["seatsEntitled", "seats_entitled"]),
        false,
    )?;
    let in_use = whole_seat_count(
        first_non_null(snapshot, &["seatsInUse", "seats_in_use"]),
        true,
    )?;
    let reserved = reserved_seat_count(reservations)?;
    Some((entitled - in_use - reserved).max(0.0))
}

fn optional_number(value: Option<f64>) -> Value {
    let Some(number) = value else {
        return Value::Null;
    };
    if number.fract() == 0.0
        && let Ok(integer) = number.to_string().parse::<i64>()
    {
        return json!(integer);
    }
    json!(number)
}

fn normalize_seat_type_value(value: &Value) -> Option<String> {
    let normalized = normalized(value);
    if normalized == "chatgpt" {
        return Some("default".to_owned());
    }
    matches!(normalized.as_str(), "default" | "prolite" | "usage_based").then_some(normalized)
}

pub(crate) fn normalize_invite_seat_type(value: &Value, fallback: &str) -> String {
    let normalized = normalized(value);
    if INVITE_SEAT_TYPES.contains(&normalized.as_str()) {
        normalized
    } else {
        fallback.to_owned()
    }
}

pub(crate) fn normalize_seat_type(value: &Value, fallback: &str) -> String {
    normalize_seat_type_value(value).unwrap_or_else(|| fallback.to_owned())
}

pub(crate) fn observed_seat_type(value: &Value) -> Option<String> {
    normalize_seat_type_value(value)
}

pub(crate) fn seat_claim_expires_at(phase: &str, from_ms: i64) -> String {
    let ttl = if phase == "accepted_pending_sync" {
        SEAT_CLAIM_ACCEPTED_TTL_MS
    } else {
        SEAT_CLAIM_TTL_MS
    };
    json::iso_from_ms(from_ms.saturating_add(ttl))
}

fn claim_time(value: &Value) -> Option<i64> {
    if !json::truthy(value) {
        return None;
    }
    json::parse_ms(&js_text(value))
}

pub(crate) fn is_seat_claim_expired(claim: &Value, now_ms: i64) -> bool {
    if let Some(explicit) = claim_time(json::at(claim, "expiresAt")) {
        return now_ms > explicit;
    }
    let Some(created) = first_truthy(claim, &["createdAt", "updatedAt"]).and_then(claim_time)
    else {
        return false;
    };
    now_ms > created.saturating_add(SEAT_CLAIM_TTL_MS)
}

pub(crate) fn reconcile_accepted_seat_usage(options: &Value) -> f64 {
    let synced = finite_number(json::at(options, "syncedUsed"));
    let baseline = finite_number(json::at(options, "usedBeforeRefill"));
    let accepted = finite_number(json::at(options, "acceptedSeats"))
        .unwrap_or(0.0)
        .max(0.0);
    let entitled = finite_number(json::at(options, "seatsEntitled"));
    let conservative = synced
        .unwrap_or(0.0)
        .max(baseline.unwrap_or(0.0) + accepted);
    match entitled {
        None => conservative,
        Some(entitled) => entitled.max(0.0).min(conservative),
    }
}

pub(crate) fn reconcile_member_seat_usage(
    snapshot: &Value,
    members: &[Value],
    checked_at: &str,
) -> Value {
    let mut assigned = serde_json::Map::new();
    assigned.insert("default".to_owned(), json!(0));
    assigned.insert("prolite".to_owned(), json!(0));
    let mut active_count = 0_u64;
    for member in members {
        if json::truthy(json::at(member, "deactivatedTime"))
            || json::truthy(json::at(member, "deactivated_time"))
        {
            continue;
        }
        active_count += 1;
        let seat_type = first_truthy(member, &["seatType", "seat_type"]).unwrap_or(&NULL);
        let kind = normalize_seat_type(seat_type, "default");
        let count = assigned.get(&kind).and_then(Value::as_u64).unwrap_or(0);
        assigned.insert(kind, json!(count + 1));
    }
    let mut output = match snapshot {
        Value::Object(object) => Value::Object(object.clone()),
        _ => Value::Object(serde_json::Map::new()),
    };
    let mut capacities = Vec::new();
    for entry in json::arr(snapshot, "seatCapacity") {
        let mut item = match entry {
            Value::Object(object) => Value::Object(object.clone()),
            _ => Value::Object(serde_json::Map::new()),
        };
        if let Some(paid) =
            whole_seat_count(first_non_null(entry, &["paid", "entitled", "total"]), false)
        {
            let kind = js_text(json::at(entry, "type"));
            let assigned_count = assigned.get(&kind).and_then(Value::as_f64).unwrap_or(0.0);
            json::set(
                &mut item,
                "available",
                optional_number(Some((paid - assigned_count).max(0.0))),
            );
        }
        capacities.push(item);
    }
    json::set(&mut output, "seatsInUse", json!(active_count));
    json::set(&mut output, "assigned", Value::Object(assigned));
    json::set(&mut output, "seatCapacity", Value::Array(capacities));
    json::set(&mut output, "usageSource", json!("members"));
    json::set(&mut output, "usageUpdatedAt", json!(checked_at));
    output
}

pub(crate) fn seat_capacity_by_type(
    snapshot: &Value,
    reservations: &Value,
) -> BTreeMap<String, Value> {
    let capacities = json::at(snapshot, "seatCapacity")
        .as_array()
        .map_or_else(|| json::arr(snapshot, "seat_capacity"), Vec::as_slice);
    let assigned = match json::at(snapshot, "assigned") {
        Value::Object(_) | Value::Array(_) => json::at(snapshot, "assigned"),
        _ => &NULL,
    };
    let mut result = BTreeMap::new();
    for entry in capacities {
        let kind = js_text(json::at(entry, "type")).trim().to_lowercase();
        if !matches!(kind.as_str(), "default" | "prolite" | "usage_based") {
            continue;
        }
        let paid = whole_seat_count(first_non_null(entry, &["paid", "entitled", "total"]), false);
        let assigned_count = whole_seat_count(json::at(assigned, &kind), true);
        let reported_available = whole_seat_count(json::at(entry, "available"), false);
        let available = match (paid, assigned_count) {
            (Some(paid), Some(assigned)) => Some((paid - assigned).max(0.0)),
            _ => reported_available,
        };
        let raw_reserved = match reservations {
            Value::Object(_) | Value::Array(_) => json::at(reservations, &kind),
            _ => &NULL,
        };
        let reserved_value = if raw_reserved.is_null() {
            json!(0)
        } else {
            raw_reserved.clone()
        };
        let reserved = whole_seat_count(&reserved_value, true);
        let remaining = match (available, reserved) {
            (Some(available), Some(reserved)) => Some((available - reserved).max(0.0)),
            _ => None,
        };
        let entry = json!({
            "type": kind.clone(),
            "paid": optional_number(paid),
            "available": optional_number(available),
            "remaining": optional_number(remaining),
            "reserved": optional_number(reserved),
        });
        result.insert(kind, entry);
    }
    result
}

fn seat_failure(code: &str, message: &str, requested: &str, seat_type: Option<&str>) -> Value {
    json!({
        "ok": false,
        "code": code,
        "message": message,
        "requested": requested,
        "seatType": seat_type.map_or(Value::Null, |value| json!(value)),
    })
}

fn seat_success(requested: &str, seat_type: &str, source: &str) -> Value {
    json!({
        "ok": true,
        "requested": requested,
        "seatType": seat_type,
        "source": source,
    })
}

pub(crate) fn select_invite_seat_type(
    mode: &Value,
    snapshot: &Value,
    reservations: &Value,
) -> Value {
    let requested = normalize_invite_seat_type(mode, "auto");
    let Some(total_remaining) = total_seat_remaining(snapshot, reservations) else {
        return seat_failure(
            "seat_capacity_unavailable",
            "total_seat_capacity_unavailable",
            &requested,
            (requested != "auto").then_some(requested.as_str()),
        );
    };
    if total_remaining < 1.0 {
        return seat_failure(
            "seat_capacity_exhausted",
            "total_seat_capacity_exhausted",
            &requested,
            (requested != "auto").then_some(requested.as_str()),
        );
    }
    let capacity = seat_capacity_by_type(snapshot, reservations);
    if requested != "auto" {
        if capacity.is_empty() {
            return seat_failure(
                "seat_capacity_unavailable",
                &format!("{requested}_seat_capacity_unavailable"),
                &requested,
                Some(&requested),
            );
        }
        match capacity.get(&requested) {
            Some(selected) => {
                let remaining = json::num(selected, "remaining");
                if remaining.is_none() {
                    return seat_failure(
                        "seat_capacity_unavailable",
                        &format!("{requested}_seat_capacity_unavailable"),
                        &requested,
                        Some(&requested),
                    );
                }
                if remaining == Some(0.0) {
                    return seat_failure(
                        "seat_type_capacity_exhausted",
                        &format!("{requested}_seat_capacity_exhausted"),
                        &requested,
                        Some(&requested),
                    );
                }
            }
            None => {
                return seat_failure(
                    "seat_type_not_entitled",
                    &format!("{requested}_seat_not_entitled"),
                    &requested,
                    Some(&requested),
                );
            }
        }
        return seat_success(&requested, &requested, "fixed");
    }

    if capacity.is_empty() {
        return seat_failure(
            "seat_capacity_unavailable",
            "seat_capacity_unavailable",
            &requested,
            None,
        );
    }
    let mut candidates: Vec<String> = capacity
        .iter()
        .filter(|(_, entry)| json::num(entry, "remaining").is_some_and(|remaining| remaining > 0.0))
        .map(|(kind, _)| kind.clone())
        .collect();
    candidates.sort_by_key(|kind| match kind.as_str() {
        "default" => 0,
        "prolite" => 1,
        "usage_based" => 2,
        _ => 99,
    });
    let Some(seat_type) = candidates.first() else {
        return seat_failure(
            "seat_capacity_exhausted",
            "all_seat_capacity_exhausted",
            &requested,
            None,
        );
    };
    seat_success(&requested, seat_type, "available_capacity")
}

pub(crate) fn should_retain_seat_claim(approval: &Value) -> bool {
    json::at(approval, "acceptAttempted").as_bool() == Some(true)
        || json::at(approval, "seatAssigned").as_bool() == Some(true)
}

pub(crate) fn invite_seat_assignment_payload(seat_type: &Value) -> Option<Value> {
    let normalized = observed_seat_type(seat_type)?;
    (normalized != "default").then(|| json!({ "seat_type": normalized }))
}

fn contains_429_word(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.windows(3).enumerate().any(|(index, window)| {
        window == b"429".as_slice()
            && (index == 0 || bytes.get(index - 1).is_none_or(|byte| !is_word_byte(*byte)))
            && bytes.get(index + 3).is_none_or(|byte| !is_word_byte(*byte))
    })
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub(crate) fn invitation_error(payload: &Value) -> Value {
    let mut raw = Value::Null;
    for key in ["errored_emails", "erroredEmails", "errors", "error"] {
        let value = json::at(payload, key);
        if !value.is_null() {
            raw = value.clone();
            break;
        }
    }
    let entries = match &raw {
        Value::Array(items) => items.clone(),
        _ if json::truthy(&raw) => vec![raw],
        _ => Vec::new(),
    };
    let mut messages = Vec::new();
    for entry in &entries {
        let message = if let Value::String(text) = entry {
            text.clone()
        } else if let Some(value) = first_truthy(entry, &["message", "error", "reason", "detail"]) {
            js_text(value)
        } else {
            serde_json::to_string(entry).unwrap_or_default()
        };
        if !message.is_empty() {
            messages.push(message);
        }
    }
    let joined = messages.join("; ");
    let fallback = first_truthy(payload, &["message", "detail"])
        .map(js_text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let message_text = if joined.is_empty() { fallback } else { joined };
    let lower = message_text.to_lowercase();
    let explicit_code = first_truthy(payload, &["code"])
        .or_else(|| first_truthy(json::at(payload, "error"), &["code"]))
        .map(js_text)
        .unwrap_or_default()
        .to_lowercase();
    let domain_ineligible = explicit_code.contains("email_domain")
        || explicit_code.contains("domain_ineligible")
        || explicit_code.contains("not_eligible")
        || lower.contains("not eligible to request workspace access")
        || lower.contains("domain is not eligible");
    let rate_limited = lower.contains("rate limit")
        || lower.contains("too many requests")
        || contains_429_word(&lower);
    let code = if domain_ineligible {
        Some("email_domain_ineligible")
    } else if rate_limited {
        Some("invite_rate_limited")
    } else if entries.is_empty() {
        None
    } else {
        Some("invite_errored_email")
    };
    json!({
        "code": code.map_or(Value::Null, |value| json!(value)),
        "message": if message_text.is_empty() { Value::Null } else { json!(message_text) },
        "entries": entries,
    })
}

fn replace_space_underscore_runs(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut in_run = false;
    for character in input.chars() {
        if character.is_whitespace() || character == '_' {
            if !in_run {
                output.push('-');
                in_run = true;
            }
        } else {
            output.push(character);
            in_run = false;
        }
    }
    output
}

pub(crate) fn is_owner_role(role: &Value) -> bool {
    let role = js_text(role).trim().to_lowercase();
    let role = replace_space_underscore_runs(&role);
    role == "owner" || role == "account-owner"
}

pub(crate) fn member_is_active(member: &Value) -> bool {
    json::truthy(json::at(member, "email"))
        && !json::truthy(json::at(member, "deactivatedTime"))
        && !json::truthy(json::at(member, "deactivated_time"))
}

pub(crate) fn child_owner_members(
    members: &[Value],
    mother_emails: &[String],
    exclude_email: &str,
) -> Vec<Value> {
    let excluded: Vec<String> = mother_emails
        .iter()
        .map(|email| email.trim().to_lowercase())
        .filter(|email| !email.is_empty())
        .collect();
    let skip = exclude_email.trim().to_lowercase();
    members
        .iter()
        .filter(|member| member_is_active(member))
        .filter(|member| {
            let email = normalized(json::at(member, "email"));
            !excluded.contains(&email) && email != skip && is_owner_role(json::at(member, "role"))
        })
        .cloned()
        .collect()
}

pub(crate) fn has_additional_child_owner(
    members: &[Value],
    mother_emails: &[String],
    exclude_email: &str,
) -> bool {
    !child_owner_members(members, mother_emails, exclude_email).is_empty()
}

pub(crate) fn select_first_child_owner(
    members: &[Value],
    mother_emails: &[String],
) -> Option<Value> {
    let mut best: Option<(i64, Value)> = None;
    for member in child_owner_members(members, mother_emails, "") {
        let joined = first_truthy(&member, &["joinedAt", "createdTime", "created_time"])
            .and_then(|value| {
                if json::truthy(value) {
                    json::parse_ms(&js_text(value))
                } else {
                    None
                }
            })
            .unwrap_or(i64::MAX);
        if best.as_ref().is_none_or(|(current, _)| joined < *current) {
            best = Some((joined, member));
        }
    }
    best.map(|(_, member)| member)
}

fn team_keys(mother: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    for key in ["accountId", "team", "id"] {
        let value = normalized(json::at(mother, key));
        if !value.is_empty() && !keys.contains(&value) {
            keys.push(value);
        }
    }
    keys
}

fn same_team(left: &[String], right: &[String]) -> bool {
    left.iter().any(|value| right.contains(value))
}

pub(crate) fn cross_workspace_membership_conflict(
    child: &Value,
    target_mother: &Value,
    mothers: &[Value],
) -> Option<Value> {
    let email = normalized(json::at(child, "email"));
    if email.is_empty() || !json::truthy(target_mother) {
        return None;
    }
    let target_keys = team_keys(target_mother);
    for mother in mothers {
        if same_team(&team_keys(mother), &target_keys) {
            continue;
        }
        let team_id = first_truthy(mother, &["accountId", "team", "id"])
            .cloned()
            .unwrap_or(Value::Null);
        let mut owner_hit = normalized(json::at(mother, "email")) == email
            || normalized(json::at(mother, "primaryOwnerEmail")) == email;
        if !owner_hit {
            owner_hit = json::arr(mother, "ownerAccounts")
                .iter()
                .any(|owner| normalized(json::at(owner, "email")) == email);
        }
        if owner_hit {
            return Some(json!({ "teamId": team_id, "reason": "other_team_owner" }));
        }
        let member_hit = json::arr(mother, "members").iter().any(|member| {
            normalized(json::at(member, "email")) == email
                && !json::truthy(json::at(member, "deactivatedTime"))
                && !json::truthy(json::at(member, "deactivated_time"))
        });
        if member_hit {
            return Some(json!({ "teamId": team_id, "reason": "other_team_member" }));
        }
        let child_id = json::at(child, "id");
        let child_id_truthy = json::truthy(child_id);
        let child_id_text = js_text(child_id);
        let claim_hit = json::arr(mother, "seatClaims").iter().any(|claim| {
            normalized(json::at(claim, "email")) == email
                || (child_id_truthy && js_text(json::at(claim, "childId")) == child_id_text)
        });
        if claim_hit {
            return Some(json!({ "teamId": team_id, "reason": "other_team_seat_claim" }));
        }
    }

    for entry in json::arr(child, "workspaceHistory") {
        let status = json::at(entry, "status").as_str();
        let Some(team_id) = first_truthy(entry, &["team", "workspaceId"]) else {
            continue;
        };
        if status == Some("active") && !target_keys.contains(&normalized(team_id)) {
            return Some(json!({
                "teamId": team_id,
                "reason": "other_team_membership",
            }));
        }
    }

    let legacy_team = json::at(child, "team");
    if json::truthy(legacy_team)
        && !target_keys.contains(&normalized(legacy_team))
        && json::at(child, "status").as_str() != Some("kicked")
    {
        let legacy_key = normalized(legacy_team);
        let removed = json::arr(child, "workspaceHistory").iter().any(|entry| {
            first_truthy(entry, &["team", "workspaceId"])
                .is_some_and(|team| normalized(team) == legacy_key)
                && matches!(
                    json::at(entry, "status").as_str(),
                    Some("kicked" | "cooldown" | "team_removed")
                )
        });
        if !removed {
            return Some(json!({
                "teamId": legacy_team,
                "reason": "other_team_membership",
            }));
        }
    }
    None
}

pub(crate) fn normalize_team_rotation_enabled(value: &Value, fallback: bool) -> bool {
    if value.is_null() || value.as_str() == Some("") {
        return fallback;
    }
    if let Some(text) = value.as_str() {
        let normalized = text.trim().to_lowercase();
        if matches!(
            normalized.as_str(),
            "false" | "0" | "off" | "disabled" | "no"
        ) {
            return false;
        }
        if matches!(normalized.as_str(), "true" | "1" | "on" | "enabled" | "yes") {
            return true;
        }
    }
    json::truthy(value)
}

pub(crate) fn team_participates_in_rotation(team: &Value) -> bool {
    normalize_team_rotation_enabled(json::at(team, "rotationEnabled"), true)
}

pub(crate) fn automatic_rotation_teams(
    teams: &[Value],
    is_configured: impl Fn(&Value) -> bool,
) -> Vec<Value> {
    teams
        .iter()
        .filter(|team| team_participates_in_rotation(team) && is_configured(team))
        .cloned()
        .collect()
}

fn role_key_untrimmed(value: &Value) -> String {
    replace_space_underscore_runs(&js_text(value).to_lowercase())
}

pub(crate) fn select_promotion_targets(
    ids: &[String],
    children: &[Value],
    members: &[Value],
    team_id: &str,
) -> Value {
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    for id in ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(child) = children
            .iter()
            .find(|child| json::at(child, "id").as_str() == Some(id.as_str()))
        else {
            skipped.push(json!({ "id": id, "reason": "child_not_found" }));
            continue;
        };
        let email = normalized(json::at(child, "email"));
        let active = json::arr(child, "workspaceHistory").iter().any(|entry| {
            json::at(entry, "team").as_str() == Some(team_id)
                && json::at(entry, "status").as_str() == Some("active")
        });
        if !active && json::at(child, "team").as_str() != Some(team_id) {
            skipped.push(json!({
                "id": id,
                "email": email,
                "reason": "child_not_in_team",
            }));
            continue;
        }
        let Some(member) = members.iter().find(|member| {
            normalized(json::at(member, "email")) == email
                && !json::truthy(json::at(member, "deactivatedTime"))
        }) else {
            skipped.push(json!({
                "id": id,
                "email": email,
                "reason": "workspace_member_not_found",
            }));
            continue;
        };
        if !json::truthy(json::at(member, "id")) {
            skipped.push(json!({
                "id": id,
                "email": email,
                "reason": "workspace_member_not_found",
            }));
            continue;
        }
        let role = role_key_untrimmed(json::at(member, "role"));
        if role == "owner" || role == "account-owner" {
            skipped.push(json!({
                "id": id,
                "email": email,
                "reason": "already_owner",
            }));
            continue;
        }
        targets.push(json!({ "child": child, "member": member }));
    }
    json!({ "targets": targets, "skipped": skipped })
}

pub(crate) fn manager_login_cooldown(
    last_attempt_at: &Value,
    cooldown_ms: i64,
    current_time_ms: i64,
) -> i64 {
    let Some(attempted) = claim_time(last_attempt_at) else {
        return 0;
    };
    let remaining = i128::from(cooldown_ms) - (i128::from(current_time_ms) - i128::from(attempted));
    i64::try_from(remaining.max(0)).unwrap_or(i64::MAX)
}

pub(crate) fn has_active_team_membership(child: &Value) -> bool {
    let history = json::arr(child, "workspaceHistory");
    if history.iter().any(|entry| {
        json::truthy(json::at(entry, "team"))
            && json::at(entry, "status").as_str() == Some("active")
    }) {
        return true;
    }
    if !json::truthy(json::at(child, "team")) {
        return false;
    }
    !history.iter().any(|entry| {
        json::at(entry, "team") == json::at(child, "team")
            && matches!(
                json::at(entry, "status").as_str(),
                Some("kicked" | "cooldown")
            )
    })
}

fn team_management_identity_lists(mothers: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut emails = Vec::new();
    let mut ids = Vec::new();
    for mother in mothers {
        for candidate in [
            json::at(mother, "email"),
            json::at(mother, "primaryOwnerEmail"),
        ] {
            let email = normalized(candidate);
            if !email.is_empty() && !emails.contains(&email) {
                emails.push(email);
            }
        }
        let mut owners = vec![mother];
        owners.extend(json::arr(mother, "ownerAccounts"));
        for owner in &owners {
            let email = normalized(json::at(owner, "email"));
            if !email.is_empty() && !emails.contains(&email) {
                emails.push(email);
            }
        }
        for owner in &owners {
            let id = js_text(json::at(owner, "linkedFreeAccountId"))
                .trim()
                .to_owned();
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    (emails, ids)
}

pub(crate) fn team_management_identities(mothers: &[Value]) -> Value {
    let (emails, ids) = team_management_identity_lists(mothers);
    json!({ "emails": emails, "ids": ids })
}

pub(crate) fn transfer_credential_ready(child: &Value) -> bool {
    if !json::truthy(child) {
        return false;
    }
    if json::truthy(json::at(child, "accessToken")) || json::truthy(json::at(child, "refreshToken"))
    {
        return true;
    }
    json::truthy(json::at(child, "email"))
        && json::truthy(json::at(child, "password"))
        && (json::truthy(json::at(child, "totp")) || json::truthy(json::at(child, "secret")))
}

pub(crate) fn transferable_free_accounts(children: &[Value], mothers: &[Value]) -> Vec<Value> {
    let (email_list, id_list) = team_management_identity_lists(mothers);
    let emails: BTreeSet<String> = email_list.into_iter().collect();
    let ids: BTreeSet<String> = id_list.into_iter().collect();
    children
        .iter()
        .filter(|child| {
            let email = normalized(json::at(child, "email"));
            let id = json::at(child, "id");
            if !json::truthy(id) || email.is_empty() {
                return false;
            }
            if json::at(child, "banStatus").as_str() == Some("banned")
                || json::at(child, "status").as_str() == Some("banned")
                || json::truthy(json::at(child, "bannedAt"))
            {
                return false;
            }
            if js_text(json::at(child, "plan")).trim().to_lowercase() == "team" {
                return false;
            }
            if has_active_team_membership(child) {
                return false;
            }
            if emails.contains(&email) || ids.contains(&js_text(id)) {
                return false;
            }
            transfer_credential_ready(child)
        })
        .cloned()
        .collect()
}

pub(crate) fn public_transfer_candidate(child: &Value) -> Value {
    let name = if json::truthy(json::at(child, "name")) {
        json::at(child, "name").clone()
    } else {
        json::at(child, "email").clone()
    };
    let nullable = |key: &str| {
        if json::truthy(json::at(child, key)) {
            json::at(child, key).clone()
        } else {
            Value::Null
        }
    };
    json!({
        "id": json::at(child, "id").clone(),
        "email": json::at(child, "email").clone(),
        "name": name,
        "plan": nullable("plan"),
        "status": nullable("status"),
        "loginStatus": nullable("loginStatus"),
        "hasAccessToken": json::truthy(json::at(child, "accessToken")),
        "hasRefreshToken": json::truthy(json::at(child, "refreshToken")),
        "hasPassword": json::truthy(json::at(child, "password")),
        "hasTotp": json::truthy(json::at(child, "totp")) || json::truthy(json::at(child, "secret")),
    })
}

fn challenge_message(message: &Value) -> bool {
    let message = js_text(message);
    for line in message.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
        let lower = line.to_lowercase();
        if let Some(index) = lower.find("cloudflare")
            && lower
                .get(index + "cloudflare".len()..)
                .is_some_and(|rest| rest.contains("challenge") || rest.contains("拦截"))
        {
            return true;
        }
    }
    false
}

pub(crate) fn is_challenge(result: &Value) -> bool {
    let error = first_truthy(result, &["errorCode", "code"])
        .map(js_text)
        .unwrap_or_default()
        .to_lowercase();
    error.contains("cloudflare_challenge")
        || error.contains("proxy_challenge_cooldown")
        || challenge_message(json::at(result, "message"))
}

pub(crate) fn quota_health(result: &Value, ban_reason: &str) -> Value {
    if !ban_reason.is_empty() {
        return json!({ "status": "banned", "accountStatus": "banned" });
    }
    if json::truthy(json::at(result, "ok")) {
        return json!({ "status": "online", "accountStatus": "healthy" });
    }
    if json::num(result, "status") == Some(401.0)
        || json::at(result, "message").as_str() == Some("missing_token")
    {
        return json!({ "status": "unconfigured", "accountStatus": "auth_required" });
    }
    json!({ "status": "probe_blocked", "accountStatus": "probe_blocked" })
}

pub(crate) fn management_health(members: &Value, subscription: &Value) -> String {
    if json::truthy(json::at(members, "ok")) {
        return if json::at(subscription, "ok") == &Value::Bool(false) {
            "degraded".to_owned()
        } else {
            "ready".to_owned()
        };
    }
    if !json::truthy(members) {
        return "unavailable".to_owned();
    }
    if is_challenge(members) {
        return "blocked".to_owned();
    }
    if json::num(members, "status") == Some(403.0) {
        return "forbidden".to_owned();
    }
    if json::num(members, "status") == Some(401.0) {
        return "auth_required".to_owned();
    }
    "blocked".to_owned()
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use serde_json::json;

    use super::*;

    fn seat_snapshot() -> Value {
        json!({
            "seatsEntitled": 15,
            "seatsInUse": 9,
            "seatCapacity": [
                { "type": "default", "paid": 10, "available": 2, "held": 0 },
                { "type": "prolite", "paid": 5, "available": 4, "held": 0 },
            ],
        })
    }

    #[test]
    fn auto_seat_policy_prefers_standard_then_premium() {
        let snapshot = seat_snapshot();
        let first = select_invite_seat_type(&json!("auto"), &snapshot, &json!({}));
        assert_eq!(json::s(&first, "seatType"), "default");

        let second = select_invite_seat_type(&json!("auto"), &snapshot, &json!({ "default": 2 }));
        assert_eq!(json::at(&second, "ok").as_bool(), Some(true));
        assert_eq!(json::s(&second, "seatType"), "prolite");
        assert_eq!(json::s(&second, "source"), "available_capacity");
    }

    #[test]
    fn fixed_seat_policy_does_not_fall_back_when_exhausted() {
        let result = select_invite_seat_type(
            &json!("default"),
            &seat_snapshot(),
            &json!({ "default": 2 }),
        );
        assert_eq!(json::at(&result, "ok").as_bool(), Some(false));
        assert_eq!(json::s(&result, "code"), "seat_type_capacity_exhausted");
    }

    #[test]
    fn total_seat_limit_blocks_even_when_type_capacity_is_reported() {
        let snapshot = json!({
            "seatsEntitled": 10,
            "seatsInUse": 10,
            "seatCapacity": [
                { "type": "default", "paid": 10, "available": 3, "held": 0 },
                { "type": "prolite", "paid": 5, "available": 2, "held": 0 },
            ],
        });
        for mode in ["auto", "default", "prolite"] {
            let result = select_invite_seat_type(&json!(mode), &snapshot, &json!({}));
            assert_eq!(json::at(&result, "ok").as_bool(), Some(false));
            assert_eq!(json::s(&result, "code"), "seat_capacity_exhausted");
            assert_eq!(json::s(&result, "message"), "total_seat_capacity_exhausted");
        }
    }

    #[test]
    fn fractional_remainders_cannot_authorize_a_whole_seat() {
        let result = select_invite_seat_type(
            &json!("default"),
            &json!({
                "seatsEntitled": 10,
                "seatsInUse": 8,
                "seatCapacity": [{ "type": "default", "paid": 10, "available": 0.5, "held": 0 }],
            }),
            &json!({}),
        );
        assert_eq!(json::s(&result, "code"), "seat_type_capacity_exhausted");

        let result = select_invite_seat_type(
            &json!("default"),
            &json!({
                "seatsEntitled": 10,
                "seatsInUse": 9.5,
                "seatCapacity": [{ "type": "default", "paid": 10, "available": 1, "held": 0 }],
            }),
            &json!({}),
        );
        assert_eq!(json::s(&result, "code"), "seat_capacity_exhausted");
    }

    #[test]
    fn member_sync_counts_chatgpt_members_as_default_seats() {
        let snapshot = reconcile_member_seat_usage(
            &json!({
                "seatCapacity": [{ "type": "default", "paid": 2, "available": 2 }],
            }),
            &[
                json!({ "email": "a@example.com", "seatType": "chatgpt" }),
                json!({ "email": "b@example.com", "seatType": "prolite" }),
            ],
            "2026-12-09T00:00:00.000Z",
        );
        assert_eq!(snapshot["assigned"]["default"], json!(1));
        assert_eq!(snapshot["assigned"]["prolite"], json!(1));
        assert_eq!(snapshot["seatCapacity"][0]["available"].as_f64(), Some(1.0));
    }

    #[test]
    fn accepted_seats_remain_counted_while_subscription_is_stale() {
        assert_eq!(
            reconcile_accepted_seat_usage(&json!({
                "syncedUsed": 5,
                "usedBeforeRefill": 5,
                "acceptedSeats": 2,
                "seatsEntitled": 10,
            })),
            7.0
        );
        assert_eq!(
            reconcile_accepted_seat_usage(&json!({
                "syncedUsed": 8,
                "usedBeforeRefill": 5,
                "acceptedSeats": 2,
                "seatsEntitled": 10,
            })),
            8.0
        );
        assert_eq!(
            reconcile_accepted_seat_usage(&json!({
                "syncedUsed": 9,
                "usedBeforeRefill": 9,
                "acceptedSeats": 2,
                "seatsEntitled": 10,
            })),
            10.0
        );
    }

    #[test]
    fn membership_conflict_covers_owner_member_and_seat_claim() {
        let target = json!({
            "id": "new",
            "accountId": "workspace-new",
            "team": "workspace-new",
            "email": "new-owner@example.com",
        });
        let old = json!({
            "id": "old",
            "accountId": "workspace-old",
            "team": "workspace-old",
            "email": "old-owner@example.com",
        });
        let mothers = [old, target.clone()];

        let owner = cross_workspace_membership_conflict(
            &json!({ "email": " OLD-OWNER@example.com ", "status": "ready" }),
            &target,
            &mothers,
        )
        .expect("owner conflict");
        assert_eq!(json::s(&owner, "reason"), "other_team_owner");

        let member = cross_workspace_membership_conflict(
            &json!({ "email": "member@example.com" }),
            &target,
            &[
                json!({
                    "id": "old",
                    "accountId": "workspace-old",
                    "members": [{ "email": "MEMBER@example.com", "role": "standard-user" }],
                }),
                target.clone(),
            ],
        )
        .expect("member conflict");
        assert_eq!(json::s(&member, "reason"), "other_team_member");

        let claim = cross_workspace_membership_conflict(
            &json!({ "id": "child-1", "email": "member@example.com" }),
            &target,
            &[
                json!({
                    "id": "old",
                    "accountId": "workspace-old",
                    "seatClaims": [{ "childId": "child-1" }],
                }),
                target.clone(),
            ],
        )
        .expect("seat claim conflict");
        assert_eq!(json::s(&claim, "reason"), "other_team_seat_claim");
    }

    #[test]
    fn former_member_and_target_workspace_are_allowed() {
        let target = json!({
            "id": "new",
            "accountId": "workspace-new",
            "team": "workspace-new",
            "email": "new-owner@example.com",
        });
        let old = json!({
            "id": "old",
            "accountId": "workspace-old",
            "team": "workspace-old",
            "email": "old-owner@example.com",
            "members": [{ "email": "member@example.com", "deactivatedTime": "2026-01-01" }],
        });
        let former = json!({
            "email": "member@example.com",
            "team": "workspace-old",
            "status": "ready",
            "workspaceHistory": [{ "team": "workspace-old", "status": "kicked" }],
        });
        assert!(
            cross_workspace_membership_conflict(&former, &target, &[old, target.clone()]).is_none()
        );

        let current = json!({
            "email": "member@example.com",
            "team": "workspace-new",
            "workspaceHistory": [{ "team": "workspace-new", "status": "active" }],
        });
        let target_with_member = json!({
            "id": "new",
            "accountId": "workspace-new",
            "team": "workspace-new",
            "email": "new-owner@example.com",
            "members": [{ "email": "member@example.com" }],
        });
        assert!(
            cross_workspace_membership_conflict(
                &current,
                &target_with_member,
                std::slice::from_ref(&target_with_member)
            )
            .is_none()
        );
    }

    #[test]
    fn promotion_targets_skip_non_members_and_existing_owners() {
        let children = [
            json!({
                "id": "current",
                "email": "Member@example.com",
                "workspaceHistory": [{ "team": "team-a", "status": "active" }],
            }),
            json!({ "id": "other", "email": "other@example.com", "team": "team-b" }),
            json!({ "id": "owner", "email": "owner@example.com", "team": "team-a" }),
            json!({
                "id": "removed",
                "email": "removed@example.com",
                "workspaceHistory": [{ "team": "team-a", "status": "kicked" }],
            }),
        ];
        let members = [
            json!({ "id": "remote-member", "email": "member@example.com", "role": "standard-user" }),
            json!({ "id": "remote-owner", "email": "owner@example.com", "role": "account-owner" }),
        ];
        let ids = [
            "current".to_owned(),
            "current".to_owned(),
            "other".to_owned(),
            "owner".to_owned(),
            "removed".to_owned(),
            "missing".to_owned(),
        ];
        let result = select_promotion_targets(&ids, &children, &members, "team-a");
        assert_eq!(result["targets"].as_array().map(Vec::len), Some(1));
        assert_eq!(result["targets"][0]["child"]["id"], json!("current"));
        assert_eq!(result["skipped"][0]["reason"], json!("child_not_in_team"));
        assert_eq!(result["skipped"][1]["reason"], json!("already_owner"));
        assert_eq!(result["skipped"][2]["reason"], json!("child_not_in_team"));
        assert_eq!(result["skipped"][3]["reason"], json!("child_not_found"));
    }

    #[test]
    fn seat_claim_ttls_and_expiry_boundaries_match_phase() {
        assert_eq!(
            seat_claim_expires_at("approval_pending", 0),
            "1970-01-01T00:30:00.000Z"
        );
        assert_eq!(
            seat_claim_expires_at("accepted_pending_sync", 0),
            "1970-01-01T02:00:00.000Z"
        );
        let now = json::parse_ms("2026-12-09T12:00:00.000Z").expect("timestamp");
        assert!(!is_seat_claim_expired(
            &json!({ "expiresAt": "2026-12-09T12:00:00.000Z" }),
            now
        ));
        assert!(is_seat_claim_expired(
            &json!({ "expiresAt": "2026-12-09T12:00:00.000Z" }),
            now + 1
        ));
        assert!(is_seat_claim_expired(
            &json!({ "createdAt": "2026-12-09T11:00:00.000Z" }),
            now
        ));
    }

    #[test]
    fn invitation_errors_use_exact_codes_and_word_boundaries() {
        assert_eq!(
            invitation_error(&json!({
                "errored_emails": [{ "error": "Too many requests (429)" }]
            }))["code"],
            json!("invite_rate_limited")
        );
        assert_eq!(
            invitation_error(&json!({
                "errored_emails": [{ "error": "error code 4290" }]
            }))["code"],
            json!("invite_errored_email")
        );
        assert_eq!(invitation_error(&json!({}))["code"], Value::Null);
    }

    #[test]
    fn owner_rotation_and_image_group_policies_keep_original_priority() {
        let owners = select_first_child_owner(
            &[
                json!({
                    "email": "late@example.com",
                    "role": "account-owner",
                    "joinedAt": "2026-12-09T13:00:00.000Z"
                }),
                json!({
                    "email": "early@example.com",
                    "role": "owner",
                    "joinedAt": "2026-12-09T11:00:00.000Z"
                }),
                json!({
                    "email": "mother@example.com",
                    "role": "owner",
                    "joinedAt": "2026-12-09T10:00:00.000Z"
                }),
            ],
            &["mother@example.com".to_owned()],
        )
        .expect("earliest child owner");
        assert_eq!(json::s(&owners, "email"), "early@example.com");

        let teams = [
            json!({ "id": "enabled", "rotationEnabled": "yes" }),
            json!({ "id": "disabled", "rotationEnabled": "off" }),
            json!({ "id": "legacy" }),
            json!({ "id": "unconfigured", "rotationEnabled": true }),
        ];
        let selected =
            automatic_rotation_teams(&teams, |team| json::s(team, "id") != "unconfigured");
        let ids: Vec<_> = selected
            .iter()
            .map(|team| json::s(team, "id").to_owned())
            .collect();
        assert_eq!(ids, vec!["enabled", "legacy"]);
    }
}
