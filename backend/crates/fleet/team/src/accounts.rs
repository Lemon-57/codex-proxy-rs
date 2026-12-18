//! 母号与子号的导入解析、合并关联与 Team 发现

use serde_json::{Value, json};

use crate::{
    auth,
    core::{Ctx, State},
    json::{self, at, fail, new_id, now_iso, set, text, truthy},
    model, policy, sync, upstream,
};

fn first_truthy<'a>(values: &[&'a Value]) -> Option<&'a Value> {
    values.iter().copied().find(|value| truthy(value))
}

fn first_non_nullish<'a>(values: &[&'a Value]) -> Option<&'a Value> {
    values.iter().copied().find(|value| !value.is_null())
}

fn truthy_or(values: &[&Value], fallback: Value) -> Value {
    first_truthy(values).map_or(fallback, Value::clone)
}

fn non_nullish_or(values: &[&Value], fallback: Value) -> Value {
    first_non_nullish(values).map_or(fallback, Value::clone)
}

fn is_js_object(value: &Value) -> bool {
    value.is_object() || value.is_array()
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Null => "null".to_owned(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn js_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Null => 0.0,
        Value::Bool(value) => {
            if *value {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(value) => value.as_f64()?,
        Value::String(value) => {
            let value = value.trim();
            if value.is_empty() {
                0.0
            } else {
                value.parse::<f64>().ok()?
            }
        }
        Value::Array(items) => match items.as_slice() {
            [] => 0.0,
            [item] => js_number(item)?,
            _ => return None,
        },
        Value::Object(_) => return None,
    };
    number.is_finite().then_some(number)
}

fn number_value(value: &Value) -> Value {
    js_number(value).map_or(Value::Null, |number| json!(number))
}

fn is_defined_nonempty(value: &Value) -> bool {
    !value.is_null() && !matches!(value, Value::String(value) if value.is_empty())
}

fn normalized_email(value: &Value) -> String {
    if !truthy(value) {
        return String::new();
    }
    js_string(value).trim().to_lowercase()
}

fn short_id() -> String {
    new_id().chars().take(8).collect()
}

pub(crate) fn credential_fields(input: &Value) -> Value {
    let empty = Value::Null;
    let credentials_input = at(input, "credentials");
    let credentials = if is_js_object(credentials_input) {
        credentials_input
    } else {
        input
    };
    let extra_input = at(input, "extra");
    let credentials_extra = at(credentials, "extra");
    let extra = if is_js_object(extra_input) {
        extra_input
    } else if is_js_object(credentials_extra) {
        credentials_extra
    } else {
        &empty
    };
    let email = first_truthy(&[
        at(input, "email"),
        at(credentials, "email"),
        at(extra, "email"),
    ])
    .map_or_else(String::new, js_string);
    let derived = upstream::quota_from_extra(extra);
    let quota_snapshot = upstream::quota_snapshot_from_input(input, extra, &derived);
    json!({
        "accessToken": truthy_or(
            &[
                at(credentials, "access_token"),
                at(credentials, "accessToken"),
                at(input, "accessToken"),
                at(input, "token"),
            ],
            json!(""),
        ),
        "refreshToken": truthy_or(
            &[
                at(credentials, "refresh_token"),
                at(credentials, "refreshToken"),
                at(input, "refreshToken"),
            ],
            json!(""),
        ),
        "accountId": truthy_or(
            &[
                at(credentials, "chatgpt_account_id"),
                at(credentials, "chatgptAccountId"),
                at(input, "accountId"),
                at(input, "workspaceId"),
            ],
            json!(""),
        ),
        "email": email,
        "planType": truthy_or(
            &[
                at(credentials, "plan_type"),
                at(credentials, "planType"),
                at(input, "planType"),
                at(input, "plan"),
            ],
            json!(""),
        ),
        "chatgptUserId": truthy_or(
            &[
                at(credentials, "chatgpt_user_id"),
                at(credentials, "chatgptUserId"),
            ],
            json!(""),
        ),
        "clientId": truthy_or(
            &[
                at(credentials, "client_id"),
                at(credentials, "clientId"),
            ],
            json!(""),
        ),
        "idToken": truthy_or(
            &[
                at(credentials, "id_token"),
                at(credentials, "idToken"),
            ],
            json!(""),
        ),
        "password": truthy_or(
            &[
                at(credentials, "password"),
                at(credentials, "pass"),
                at(input, "password"),
            ],
            json!(""),
        ),
        "totp": truthy_or(
            &[
                at(credentials, "totp"),
                at(credentials, "two_factor_secret"),
                at(credentials, "twoFactorSecret"),
                at(input, "totp"),
                at(input, "twoFactorSecret"),
            ],
            json!(""),
        ),
        "expiresAt": truthy_or(
            &[
                at(credentials, "expires_at"),
                at(credentials, "expiresAt"),
            ],
            Value::Null,
        ),
        "quota5h": non_nullish_or(
            &[at(input, "quota5h"), at(&derived, "quota5h")],
            Value::Null,
        ),
        "quota7d": non_nullish_or(
            &[at(input, "quota7d"), at(&derived, "quota7d")],
            Value::Null,
        ),
        "quotaSnapshot": quota_snapshot,
        "quota5hResetAfterSeconds": non_nullish_or(
            &[
                at(input, "quota5hResetAfterSeconds"),
                at(extra, "codex_5h_reset_after_seconds"),
            ],
            Value::Null,
        ),
        "quota7dResetAfterSeconds": non_nullish_or(
            &[
                at(input, "quota7dResetAfterSeconds"),
                at(extra, "codex_7d_reset_after_seconds"),
            ],
            Value::Null,
        ),
        "quota5hResetAt": non_nullish_or(
            &[
                at(input, "quota5hResetAt"),
                at(extra, "codex_5h_reset_at"),
            ],
            Value::Null,
        ),
        "quota7dResetAt": non_nullish_or(
            &[
                at(input, "quota7dResetAt"),
                at(extra, "codex_7d_reset_at"),
            ],
            Value::Null,
        ),
        "quotaUpdatedAt": non_nullish_or(
            &[
                at(input, "quotaUpdatedAt"),
                at(extra, "codex_usage_updated_at"),
                at(&quota_snapshot, "updatedAt"),
            ],
            Value::Null,
        ),
    })
}

pub(crate) fn child_from_imported_account(item: &Value) -> Value {
    let fields = credential_fields(item);
    let access_token = at(&fields, "accessToken").clone();
    let refresh_token = at(&fields, "refreshToken").clone();
    let password = at(&fields, "password").clone();
    let token = access_token
        .as_str()
        .filter(|value| !value.is_empty())
        .map_or_else(|| "待登录获取 AT".to_owned(), model::preview);
    let initial_status = truthy_or(
        &[at(item, "status")],
        if truthy(&access_token) {
            json!("ready")
        } else if truthy(&password) {
            json!("login_required")
        } else {
            json!("unconfigured")
        },
    );
    let workspace_history = at(item, "workspaceHistory")
        .as_array()
        .cloned()
        .map_or_else(|| json!([]), Value::Array);
    json!({
        "id": truthy_or(
            &[at(item, "id")],
            json!(format!("child_{}", short_id())),
        ),
        "email": at(&fields, "email").clone(),
        "password": password,
        "totp": at(&fields, "totp").clone(),
        "accessToken": access_token,
        "refreshToken": refresh_token,
        "accountId": at(&fields, "accountId").clone(),
        "chatgptUserId": at(&fields, "chatgptUserId").clone(),
        "clientId": at(&fields, "clientId").clone(),
        "idToken": at(&fields, "idToken").clone(),
        "expiresAt": at(&fields, "expiresAt").clone(),
        "plan": truthy_or(&[at(&fields, "planType")], json!("待检测")),
        "tokenScope": "free",
        "token": token,
        "status": initial_status,
        "quota5h": at(&fields, "quota5h").clone(),
        "quota7d": at(&fields, "quota7d").clone(),
        "quotaSnapshot": at(&fields, "quotaSnapshot").clone(),
        "quota5hResetAfterSeconds": at(&fields, "quota5hResetAfterSeconds").clone(),
        "quota7dResetAfterSeconds": at(&fields, "quota7dResetAfterSeconds").clone(),
        "quota5hResetAt": at(&fields, "quota5hResetAt").clone(),
        "quota7dResetAt": at(&fields, "quota7dResetAt").clone(),
        "quotaUpdatedAt": at(&fields, "quotaUpdatedAt").clone(),
        "team": truthy_or(&[at(item, "team")], Value::Null),
        "joinedAt": truthy_or(&[at(item, "joinedAt")], Value::Null),
        "nextRetry": truthy_or(&[at(item, "nextRetry")], Value::Null),
        "workspaceHistory": workspace_history,
        "createdAt": truthy_or(&[at(item, "createdAt")], json!(now_iso())),
        "importedAt": now_iso(),
    })
}

pub(crate) fn owner_account_from_imported_account(item: &Value) -> Value {
    let fields = credential_fields(item);
    json!({
        "email": at(&fields, "email").clone(),
        "name": truthy_or(
            &[at(item, "name"), at(&fields, "email")],
            json!(""),
        ),
        "password": at(&fields, "password").clone(),
        "totp": at(&fields, "totp").clone(),
        "accessToken": at(&fields, "accessToken").clone(),
        "refreshToken": at(&fields, "refreshToken").clone(),
        "accountId": at(&fields, "accountId").clone(),
        "chatgptUserId": at(&fields, "chatgptUserId").clone(),
        "clientId": at(&fields, "clientId").clone(),
        "idToken": at(&fields, "idToken").clone(),
        "expiresAt": at(&fields, "expiresAt").clone(),
        "planType": truthy_or(&[at(&fields, "planType")], json!("team")),
        "tokenScope": "team",
        "quota5h": at(&fields, "quota5h").clone(),
        "quota7d": at(&fields, "quota7d").clone(),
        "quotaSnapshot": at(&fields, "quotaSnapshot").clone(),
        "quota5hResetAfterSeconds": at(&fields, "quota5hResetAfterSeconds").clone(),
        "quota7dResetAfterSeconds": at(&fields, "quota7dResetAfterSeconds").clone(),
        "quota5hResetAt": at(&fields, "quota5hResetAt").clone(),
        "quota7dResetAt": at(&fields, "quota7dResetAt").clone(),
        "quotaUpdatedAt": at(&fields, "quotaUpdatedAt").clone(),
    })
}

pub(crate) fn mother_from_imported_account(item: &Value) -> Value {
    let fields = credential_fields(item);
    let rotation_enabled = non_nullish_or(
        &[at(item, "rotationEnabled"), at(item, "rotation_enabled")],
        Value::Null,
    );
    let invite_seat_type = non_nullish_or(
        &[at(item, "inviteSeatType"), at(item, "invite_seat_type")],
        Value::Null,
    );
    let daily_rotation_limit = non_nullish_or(
        &[
            at(item, "dailyRotationLimit"),
            at(item, "daily_rotation_limit"),
        ],
        Value::Null,
    );
    let seats = if at(item, "seats").is_null() {
        Value::Null
    } else {
        number_value(at(item, "seats"))
    };
    let used = if at(item, "used").is_null() {
        Value::Null
    } else {
        number_value(at(item, "used"))
    };
    json!({
        "id": truthy_or(
            &[at(item, "id")],
            json!(format!("mother_{}", short_id())),
        ),
        "email": at(&fields, "email").clone(),
        "name": truthy_or(
            &[at(item, "name"), at(&fields, "email")],
            json!("未命名母号"),
        ),
        "password": at(&fields, "password").clone(),
        "totp": at(&fields, "totp").clone(),
        "team": truthy_or(
            &[
                at(&fields, "accountId"),
                at(item, "team"),
                at(item, "workspaceName"),
            ],
            json!(""),
        ),
        "teamName": truthy_or(
            &[
                at(item, "teamName"),
                at(item, "displayName"),
                at(item, "workspaceName"),
                at(item, "workspace_name"),
            ],
            json!(""),
        ),
        "rotationMode": if at(item, "rotationMode").as_str() == Some("rotating") {
            "rotating"
        } else {
            "fixed"
        },
        "rotationEnabled": policy::normalize_team_rotation_enabled(&rotation_enabled, true),
        "inviteSeatType": policy::normalize_invite_seat_type(&invite_seat_type, "auto"),
        "dailyRotationLimit": model::normalize_daily_rotation_limit(&daily_rotation_limit, 3),
        "primaryOwnerEmail": truthy_or(
            &[
                at(item, "primaryOwnerEmail"),
                at(item, "primary_owner_email"),
                at(&fields, "email"),
            ],
            json!(""),
        ),
        "seats": seats,
        "used": used,
        "accessToken": at(&fields, "accessToken").clone(),
        "refreshToken": at(&fields, "refreshToken").clone(),
        "accountId": at(&fields, "accountId").clone(),
        "chatgptUserId": at(&fields, "chatgptUserId").clone(),
        "clientId": at(&fields, "clientId").clone(),
        "idToken": at(&fields, "idToken").clone(),
        "expiresAt": at(&fields, "expiresAt").clone(),
        "planType": truthy_or(&[at(&fields, "planType")], Value::Null),
        "tokenScope": "team",
        "quotaSnapshot": at(&fields, "quotaSnapshot").clone(),
        "ownerAccounts": [owner_account_from_imported_account(item)],
        "status": "unconfigured",
        "lastCheck": null,
        "createdAt": truthy_or(&[at(item, "createdAt")], json!(now_iso())),
    })
}

pub(crate) fn merge_imported_mother(mother: &mut Value, item: &Value) -> Value {
    let imported = mother_from_imported_account(item);
    let owner = at(&imported, "ownerAccounts")
        .as_array()
        .and_then(|owners| owners.first())
        .cloned();
    let owners = json::array_at(mother, "ownerAccounts");
    if let Some(owner) = owner {
        let owner_email = at(&owner, "email");
        if truthy(owner_email) {
            let email_key = normalized_email(owner_email);
            let existing = owners.iter_mut().find(|entry| {
                let email = at(entry, "email");
                truthy(email) && normalized_email(email) == email_key
            });
            if let Some(existing) = existing {
                if let Some(fields) = owner.as_object() {
                    let target = json::object_of(existing);
                    for (key, value) in fields {
                        if is_defined_nonempty(value) {
                            target.insert(key.clone(), value.clone());
                        }
                    }
                }
            } else {
                owners.push(owner);
            }
        }
    }
    for key in [
        "teamName",
        "seats",
        "used",
        "accountId",
        "team",
        "subscription",
        "seatSnapshot",
        "dailyRotationLimit",
        "inviteSeatType",
        "rotationEnabled",
    ] {
        let current = at(mother, key);
        let imported_value = at(&imported, key);
        let current_empty =
            current.is_null() || matches!(current, Value::String(value) if value.is_empty());
        if current_empty && is_defined_nonempty(imported_value) {
            set(mother, key, imported_value.clone());
        }
    }
    if truthy(at(mother, "accountId")) {
        let team = js_string(at(mother, "accountId"));
        set(mother, "team", json!(team.trim()));
    }
    for key in ["accessToken", "refreshToken", "email", "name"] {
        if !truthy(at(mother, key)) && truthy(at(&imported, key)) {
            set(mother, key, at(&imported, key).clone());
        }
    }
    mother.clone()
}

pub(crate) fn migrate_team_memberships(st: &mut State, old_team: &str, new_team: &str) {
    if old_team.is_empty() || new_team.is_empty() || old_team == new_team {
        return;
    }
    for child in &mut st.children {
        if at(child, "team").as_str() == Some(old_team) {
            set(child, "team", json!(new_team));
        }
        if let Some(history) = child
            .get_mut("workspaceHistory")
            .and_then(Value::as_array_mut)
        {
            for entry in history {
                if at(entry, "team").as_str() == Some(old_team) {
                    set(entry, "team", json!(new_team));
                }
            }
        }
        if let Some(snapshot) = child
            .get_mut("memberSnapshot")
            .and_then(Value::as_object_mut)
            && snapshot.get("team").and_then(Value::as_str) == Some(old_team)
        {
            snapshot.insert("team".to_owned(), json!(new_team));
        }
        if let Some(tokens) = child
            .get_mut("workspaceTokens")
            .and_then(Value::as_object_mut)
            && let Some(old_value) = tokens.get(old_team).cloned()
            && truthy(&old_value)
        {
            let next = tokens
                .get(new_team)
                .filter(|value| truthy(value))
                .cloned()
                .unwrap_or(old_value);
            tokens.insert(new_team.to_owned(), next);
            tokens.remove(old_team);
        }
    }
}

fn role_key(value: &Value) -> String {
    let mut result = String::new();
    let mut separator = false;
    for character in js_string(value).to_lowercase().chars() {
        if character.is_whitespace() || character == '_' {
            separator = true;
        } else {
            if separator {
                result.push('-');
                separator = false;
            }
            result.push(character);
        }
    }
    if separator {
        result.push('-');
    }
    result
}

pub(crate) async fn authenticate_team_owner(ctx: &Ctx, record: &Value, options: &Value) -> Value {
    let workspace_id = at(options, "workspaceId").as_str().unwrap_or("");
    let mut login_options = json!({ "discover": true });
    if !workspace_id.is_empty() {
        set(&mut login_options, "workspaceId", json!(workspace_id));
    }
    let result = auth::protocol_login(ctx, record, &login_options).await;
    if !json::ok(&result) {
        return result;
    }
    let access_token =
        first_truthy(&[at(&result, "accessToken")]).map_or_else(String::new, js_string);
    let claims = upstream::access_token_claims(&access_token);
    let account_id = text(&claims, "accountId");
    let plan_type = text(&claims, "planType").to_lowercase();
    let plan_allowed = matches!(
        plan_type.as_str(),
        "team" | "business" | "enterprise" | "education" | "edu"
    );
    if account_id.is_empty()
        || !plan_allowed
        || (!workspace_id.is_empty() && account_id != workspace_id)
    {
        return fail(
            409,
            "team_token_mismatch",
            "登录返回的凭据不是目标 Team 空间，原账号已保留",
        );
    }
    let claim_email = normalized_email(at(&claims, "email"));
    let record_email = normalized_email(at(record, "email"));
    if !claim_email.is_empty() && claim_email != record_email {
        return fail(
            409,
            "team_email_mismatch",
            "登录返回的账号与输入邮箱不一致，原账号已保留",
        );
    }
    let device_id = text(at(&result, "session"), "deviceId");
    let team_name = at(&result, "workspaces")
        .as_array()
        .and_then(|workspaces| {
            workspaces
                .iter()
                .find(|workspace| at(workspace, "id").as_str() == Some(account_id.as_str()))
        })
        .map(|workspace| truthy_or(&[at(workspace, "name")], json!("")))
        .unwrap_or_else(|| json!(""));
    let authenticated = json!({
        "email": truthy_or(&[at(record, "email")], json!(record_email)),
        "name": truthy_or(
            &[at(record, "name"), at(record, "email")],
            json!(""),
        ),
        "password": at(record, "password").clone(),
        "totp": truthy_or(
            &[at(record, "totp"), at(record, "secret")],
            json!(""),
        ),
        "accessToken": access_token,
        "refreshToken": truthy_or(&[at(&result, "refreshToken")], json!("")),
        "idToken": truthy_or(&[at(&result, "idToken")], json!("")),
        "accountId": account_id,
        "chatgptUserId": text(&claims, "userId"),
        "clientId": text(&claims, "clientId"),
        "expiresAt": truthy_or(&[at(&claims, "expiresAt")], Value::Null),
        "planType": text(&claims, "planType"),
        "deviceId": device_id,
        "teamName": team_name,
    });
    let probe = upstream::query_all_workspace_members(ctx, &authenticated, "").await;
    if !json::ok(&probe) {
        let status = json::status(&probe);
        let message = text(&probe, "message");
        let message = if message.is_empty() {
            "成员读取失败".to_owned()
        } else {
            message
        };
        return fail(
            if status == 0 { 502 } else { status },
            "team_management_probe_failed",
            &format!("无法验证 Team 管理权限：{message}，原账号已保留"),
        );
    }
    let owner = at(&probe, "items").as_array().and_then(|members| {
        members.iter().find(|member| {
            let email = at(member, "email");
            normalized_email(email) == record_email
        })
    });
    let role = owner.map_or_else(String::new, |owner| role_key(at(owner, "role")));
    let is_admin = matches!(
        role.as_str(),
        "owner" | "account-owner" | "admin" | "account-admin"
    );
    let deactivated = owner.is_some_and(|owner| truthy(at(owner, "deactivatedTime")));
    if owner.is_none() || deactivated || !is_admin {
        return fail(
            403,
            "team_owner_required",
            "该账号不是此 Team 的所有者或管理员，原账号已保留",
        );
    }
    let invitations = crate::join::pending_invitations(ctx, &authenticated)
        .await
        .ok();
    json!({
        "ok": true,
        "status": 200,
        "record": authenticated,
        "members": at(&probe, "items").clone(),
        "invitations": invitations,
    })
}

fn existing_onboarded_team(st: &State, account_id: &str) -> Option<usize> {
    let account_id = account_id.trim().to_lowercase();
    st.mothers.iter().position(|mother| {
        let configured = truthy_or(&[at(mother, "accountId"), at(mother, "team")], json!(""));
        js_string(&configured).trim().to_lowercase() == account_id
    })
}

fn merge_object(target: &mut Value, source: &Value) {
    if let Some(fields) = source.as_object() {
        let target = json::object_of(target);
        for (key, value) in fields {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn merge_onboarded_record(target: &mut Value, source: &Value) {
    if let Some(fields) = source.as_object() {
        let target = json::object_of(target);
        for (key, value) in fields {
            let credential = matches!(
                key.as_str(),
                "password"
                    | "totp"
                    | "accessToken"
                    | "refreshToken"
                    | "accountId"
                    | "chatgptUserId"
                    | "clientId"
                    | "idToken"
                    | "expiresAt"
            );
            if credential && !truthy(value) {
                continue;
            }
            target.insert(key.clone(), value.clone());
        }
    }
}

fn commit_onboarded_team_inner(
    st: &mut State,
    result: &Value,
    child_id: &str,
    pending_mother_id: &str,
    setup_config: &Value,
) -> Value {
    let item = at(result, "record");
    let account_id = text(item, "accountId");
    let mother_id = if let Some(position) = existing_onboarded_team(st, &account_id) {
        let mother = match st.mothers.get_mut(position) {
            Some(mother) => mother,
            None => return Value::Null,
        };
        merge_imported_mother(mother, item);
        let same_email =
            normalized_email(at(mother, "email")) == normalized_email(at(item, "email"));
        if same_email {
            let team_name = truthy_or(&[at(mother, "teamName"), at(item, "teamName")], json!(""));
            merge_onboarded_record(mother, item);
            set(mother, "teamName", team_name);
        }
        text(mother, "id")
    } else {
        let mut seed = if pending_mother_id.is_empty() {
            json!({})
        } else {
            st.mother(pending_mother_id)
                .cloned()
                .unwrap_or_else(|| json!({}))
        };
        merge_onboarded_record(&mut seed, item);
        merge_object(&mut seed, setup_config);
        if !pending_mother_id.is_empty() {
            set(&mut seed, "id", json!(pending_mother_id));
        }
        let mut mother = mother_from_imported_account(&seed);
        set(
            &mut mother,
            "deviceId",
            truthy_or(&[at(item, "deviceId")], json!("")),
        );
        let id = text(&mother, "id");
        st.mothers.push(mother);
        id
    };
    st.update_mother(&mother_id, |mother| {
        if let Some(members) = at(result, "members").as_array() {
            let now = now_iso();
            if let Some(invites) = at(result, "invitations").as_array() {
                let roster = json!({
                    "ok": true, "status": 200, "message": "ok",
                    "items": members, "invitations": invites,
                });
                sync::save_roster(mother, &roster, &now);
            } else {
                // A member-only read cannot replace a verified invitation snapshot.
                set(mother, "members", json!(members));
                if at(mother, "officialRoster").is_null() {
                    set(mother, "lastSuccessfulMembersSyncAt", json!(now));
                }
                let failure = fail(502, "invitations_failed", "成员已读取，邀请名单未核实");
                sync::save_roster(mother, &failure, &now);
            }
        }
        set(mother, "status", json!("online"));
    });
    if !child_id.is_empty() {
        st.children.retain(|child| text(child, "id") != child_id);
    }
    if !pending_mother_id.is_empty() && pending_mother_id != mother_id {
        st.mothers
            .retain(|mother| text(mother, "id") != pending_mother_id);
    }
    st.mother(&mother_id).cloned().unwrap_or(Value::Null)
}

fn normalize_team_setup_failure(result: &Value) -> Value {
    let code = first_truthy(&[at(result, "code")]).map_or_else(String::new, js_string);
    let message = first_truthy(&[at(result, "message")])
        .map_or_else(String::new, |value| js_string(value).trim().to_owned());
    let lower_message = message.to_lowercase();
    if code == "phone_verification_required"
        || lower_message.contains("add-phone")
        || message.contains("需要手机号验证")
    {
        return json!({
            "code": "phone_verification_required",
            "message": "该 OpenAI 账号需要手机号验证。本工具不会自动接码；请先在浏览器登录 OpenAI 完成手机验证（短信），再回到本页点击“继续识别并保存 Team”。",
            "needsInput": true,
            "phoneVerificationRequired": true,
            "actionUrl": "https://auth.openai.com/log-in",
        });
    }
    if lower_message.contains("login failed") || lower_message.contains("try again or seek help") {
        let code = if code == "password_invalid" || code.is_empty() {
            "login_failed_generic".to_owned()
        } else {
            code
        };
        return json!({
            "code": code,
            "message": "OpenAI 登录失败：请确认邮箱、密码和 2FA 正确；如果确认无误，该账号可能需要手机号或浏览器验证。请先在浏览器登录 OpenAI 完成验证，再回来重试。",
            "needsInput": true,
            "phoneVerificationRequired": false,
            "actionUrl": "https://auth.openai.com/log-in",
        });
    }
    json!({
        "code": code,
        "message": message,
        "needsInput": truthy(at(result, "needsInput")),
        "phoneVerificationRequired": false,
        "actionUrl": "",
    })
}

fn setup_config(input: &Value) -> Value {
    let mut config = json!({});
    let Some(fields) = input.as_object() else {
        return config;
    };
    for key in [
        "teamName",
        "rotationEnabled",
        "rotationMode",
        "primaryOwnerEmail",
        "dailyRotationLimit",
        "inviteSeatType",
    ] {
        if let Some(value) = fields.get(key)
            && !matches!(value, Value::String(value) if value.is_empty())
        {
            set(&mut config, key, value.clone());
        }
    }
    config
}

fn setup_record(input: &Value, stored: Option<&Value>, fields: &Value) -> Value {
    let mut record = if let Some(stored) = stored {
        stored.clone()
    } else {
        fields.clone()
    };
    if let Some(stored) = stored {
        for key in ["email", "password", "totp"] {
            if truthy(at(fields, key)) {
                set(&mut record, key, at(fields, key).clone());
            }
        }
        let name = truthy_or(
            &[at(input, "name"), at(stored, "name"), at(stored, "email")],
            json!(""),
        );
        set(&mut record, "name", name);
    } else {
        set(
            &mut record,
            "name",
            truthy_or(&[at(input, "name"), at(fields, "email")], json!("")),
        );
    }
    json::del(&mut record, "mailboxUrl");
    record
}

pub(crate) async fn discover_and_save_team(ctx: &Ctx, st: &mut State, input: &Value) -> Value {
    if truthy(at(input, "setupId")) {
        return json!({
            "ok": false,
            "status": 409,
            "message": "空间选择会话已过期，请重新登录",
            "code": "team_setup_expired",
        });
    }
    let child_id = at(input, "childId").as_str().unwrap_or("");
    let mother_id = at(input, "motherId").as_str().unwrap_or("");
    let pending_mother = if mother_id.is_empty() {
        None
    } else {
        let Some(mother) = model::find_mother(st, mother_id) else {
            return json!({
                "ok": false,
                "status": 404,
                "message": "mother_not_found",
            });
        };
        Some(mother.clone())
    };
    let child = if child_id.is_empty() {
        None
    } else {
        let Some(child) = model::find_child(st, child_id) else {
            return json!({
                "ok": false,
                "status": 404,
                "message": "account_not_found",
            });
        };
        Some(child.clone())
    };
    if child.as_ref().is_some_and(sync::child_is_banned) {
        return json!({
            "ok": false,
            "status": 409,
            "message": "封禁账号不能转为 Team",
        });
    }
    if child
        .as_ref()
        .is_some_and(model::child_has_active_team_membership)
    {
        return json!({
            "ok": false,
            "status": 409,
            "message": "该账号已加入 Team，请通过所有者账密添加空间，保留现有成员记录",
        });
    }
    let fields = credential_fields(input);
    let stored = child.as_ref().or(pending_mother.as_ref());
    let record = setup_record(input, stored, &fields);
    if !truthy(at(&record, "email"))
        || !truthy(at(&record, "password"))
        || (!truthy(at(&record, "totp")) && !truthy(at(&record, "secret")))
    {
        return json!({
            "ok": false,
            "status": 400,
            "message": "请提供 Team 所有者邮箱、密码和 2FA Secret",
        });
    }
    let no_mother = Value::Null;
    let pending_ref = pending_mother.as_ref().unwrap_or(&no_mother);
    let workspace_id = first_truthy(&[
        at(input, "workspaceId"),
        at(input, "accountId"),
        at(pending_ref, "accountId"),
    ])
    .map_or_else(String::new, |value| js_string(value).trim().to_owned());
    let options = json!({ "workspaceId": workspace_id });
    let result = authenticate_team_owner(ctx, &record, &options).await;
    if !json::ok(&result) {
        let failure = normalize_team_setup_failure(&result);
        let code = text(&failure, "code");
        let message = text(&failure, "message");
        if !mother_id.is_empty() {
            st.update_mother(mother_id, |mother| {
                set(
                    mother,
                    "lastTeamSetup",
                    json!({
                        "ok": false,
                        "code": code,
                        "message": message,
                        "attemptedAt": now_iso(),
                    }),
                );
            });
        }
        st.add_history(
            "发现 Team 空间",
            &format!("Team 空间发现失败：{message}"),
            "partial",
            &json!({}),
        );
        ctx.checkpoint(st).await;
        let status = json::status(&result);
        return json!({
            "ok": false,
            "status": if status == 0 { 502 } else { status },
            "code": code,
            "message": message,
            "needsInput": truthy(at(&failure, "needsInput")),
            "phoneVerificationRequired": truthy(at(&failure, "phoneVerificationRequired")),
            "actionUrl": truthy_or(&[at(&failure, "actionUrl")], Value::Null),
            "browserRequired": truthy(at(&result, "browserRequired")),
            "authUrl": truthy_or(&[at(&result, "authUrl")], Value::Null),
            "workspaces": truthy_or(&[at(&result, "workspaces")], json!([])),
        });
    }
    let config = setup_config(input);
    let mother = commit_onboarded_team_inner(st, &result, child_id, mother_id, &config);
    let saved_id = text(&mother, "id");
    if saved_id.is_empty() {
        return fail(500, "internal_error", "保存 Team 失败");
    }
    st.update_mother(&saved_id, |mother| {
        set(
            mother,
            "lastTeamSetup",
            json!({ "ok": true, "attemptedAt": now_iso() }),
        );
    });
    st.add_history(
        "添加 Team",
        if child_id.is_empty() {
            "已识别空间并验证管理权限"
        } else {
            "已识别空间并验证管理权限，已从 Free 池转入 Team 管理"
        },
        "success",
        &json!({}),
    );
    ctx.checkpoint(st).await;
    let mother_for_subscription = st.mother(&saved_id).cloned().unwrap_or(Value::Null);
    let subscription_result =
        upstream::query_workspace_subscription(ctx, &mother_for_subscription).await;
    let subscription = at(&subscription_result, "subscription");
    if truthy(subscription) {
        sync::apply_mother_subscription(st, &saved_id, subscription);
    }
    st.update_mother(&saved_id, |mother| {
        set(
            mother,
            "lastSubscriptionProbe",
            json!({
                "ok": truthy(at(&subscription_result, "ok")),
                "status": at(&subscription_result, "status").clone(),
                "message": at(&subscription_result, "message").clone(),
            }),
        );
    });
    ctx.checkpoint(st).await;
    let subscription_ok = truthy(at(&subscription_result, "ok"));
    let warning = if subscription_ok {
        Value::Null
    } else {
        json!(format!(
            "Team 已保存，席位订阅暂未同步：{}",
            text(&subscription_result, "message")
        ))
    };
    let public_mother = st
        .mother(&saved_id)
        .map(|mother| model::public_mother(st, mother))
        .unwrap_or(Value::Null);
    let mut state = model::public_state(st);
    json::del(&mut state, "history");
    json!({
        "ok": true,
        "status": 200,
        "message": "已识别并保存 Team",
        "mother": public_mother,
        "warning": warning,
        "state": state,
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use serde_json::json;

    use super::*;

    #[test]
    fn credential_aliases_fill_fields_without_removed_outputs() {
        let fields = credential_fields(&json!({
            "email": "owner@example.invalid",
            "credentials": {
                "access_token": "AT_PLACEHOLDER",
                "refresh_token": "RT_PLACEHOLDER",
                "chatgpt_account_id": "WORKSPACE_PLACEHOLDER",
                "plan_type": "team",
                "chatgpt_user_id": "USER_PLACEHOLDER",
                "client_id": "CLIENT_PLACEHOLDER",
                "id_token": "ID_PLACEHOLDER",
                "organization_id": "ORG_PLACEHOLDER",
                "two_factor_secret": "TOTP_PLACEHOLDER",
                "pass": "PASS_PLACEHOLDER",
                "mailbox_url": "MAILBOX_PLACEHOLDER",
            },
            "sub2api": {},
            "importSource": "sub2api",
            "modelMapping": {"placeholder": true},
            "concurrency": 7,
            "priority": 9,
            "rateMultiplier": 2,
            "autoPauseOnExpired": true,
            "extra": {"email": "ignored@example.invalid"}
        }));
        assert_eq!(fields["accessToken"], "AT_PLACEHOLDER");
        assert_eq!(fields["refreshToken"], "RT_PLACEHOLDER");
        assert_eq!(fields["accountId"], "WORKSPACE_PLACEHOLDER");
        assert_eq!(fields["planType"], "team");
        assert_eq!(fields["password"], "PASS_PLACEHOLDER");
        assert_eq!(fields["totp"], "TOTP_PLACEHOLDER");
        for removed in [
            "mailboxUrl",
            "modelMapping",
            "concurrency",
            "priority",
            "rateMultiplier",
            "autoPauseOnExpired",
            "extra",
            "sub2api",
            "sub2apiImported",
            "importSource",
            "organizationId",
            "subscriptionExpiresAt",
        ] {
            assert!(fields.get(removed).is_none(), "{removed} should be omitted");
        }
    }

    #[test]
    fn imported_child_and_mother_do_not_keep_removed_fields() {
        let child = child_from_imported_account(&json!({
            "email": "child@example.invalid",
            "password": "PASS_PLACEHOLDER",
            "totp": "TOTP_PLACEHOLDER",
            "mailboxUrl": "MAILBOX_PLACEHOLDER",
            "importSource": "sub2api",
            "sub2apiImported": true,
            "modelMapping": {"placeholder": true},
            "extra": {"placeholder": true},
            "organizationId": "ORG_PLACEHOLDER",
            "subscriptionExpiresAt": "2027-01-01T00:00:00.000Z",
            "workspaceHistory": []
        }));
        assert_eq!(child["plan"], "待检测");
        assert_eq!(child["status"], "login_required");
        assert_eq!(child["tokenScope"], "free");
        assert!(
            child["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("child_"))
        );
        for removed in [
            "mailboxUrl",
            "importSource",
            "sub2apiImported",
            "modelMapping",
            "extra",
            "organizationId",
            "subscriptionExpiresAt",
        ] {
            assert!(child.get(removed).is_none(), "{removed} should be omitted");
        }

        let mother = mother_from_imported_account(&json!({
            "email": "owner@example.invalid",
            "password": "PASS_PLACEHOLDER",
            "totp": "TOTP_PLACEHOLDER",
            "accountId": "WORKSPACE_PLACEHOLDER",
            "mailboxUrl": "MAILBOX_PLACEHOLDER",
            "sub2apiIntegrationId": "INTEGRATION_PLACEHOLDER",
            "syncOwnerToSub2api": true,
            "organizationId": "ORG_PLACEHOLDER",
            "subscriptionExpiresAt": "2027-01-01T00:00:00.000Z"
        }));
        assert_eq!(mother["team"], "WORKSPACE_PLACEHOLDER");
        assert_eq!(mother["status"], "unconfigured");
        assert_eq!(mother["tokenScope"], "team");
        assert_eq!(mother["rotationMode"], "fixed");
        assert_eq!(mother["rotationEnabled"], true);
        assert_eq!(mother["inviteSeatType"], "auto");
        assert_eq!(mother["dailyRotationLimit"], 3);
        assert_eq!(mother["primaryOwnerEmail"], "owner@example.invalid");
        assert_eq!(mother["ownerAccounts"].as_array().map(Vec::len), Some(1));
        for removed in [
            "mailboxUrl",
            "sub2apiIntegrationId",
            "syncOwnerToSub2api",
            "organizationId",
            "subscriptionExpiresAt",
        ] {
            assert!(mother.get(removed).is_none(), "{removed} should be omitted");
        }
    }

    #[test]
    fn merging_mother_keeps_primary_values_and_fills_missing_credentials() {
        let mut mother = json!({
            "email": "owner@example.invalid",
            "name": "Kept name",
            "teamName": "Kept team",
            "dailyRotationLimit": 5,
            "accessToken": "OLD_AT_PLACEHOLDER",
            "ownerAccounts": [{
                "email": "owner@example.invalid",
                "password": "OLD_PASS_PLACEHOLDER"
            }]
        });
        merge_imported_mother(
            &mut mother,
            &json!({
                "email": "owner@example.invalid",
                "name": "Imported name",
                "teamName": "Imported team",
                "accountId": "WORKSPACE_PLACEHOLDER",
                "password": "NEW_PASS_PLACEHOLDER",
                "totp": "NEW_TOTP_PLACEHOLDER",
                "accessToken": "NEW_AT_PLACEHOLDER",
                "dailyRotationLimit": 1
            }),
        );
        assert_eq!(mother["teamName"], "Kept team");
        assert_eq!(mother["dailyRotationLimit"], 5);
        assert_eq!(mother["name"], "Kept name");
        assert_eq!(mother["team"], "WORKSPACE_PLACEHOLDER");
        assert!(mother["password"].is_null());
        assert!(mother["totp"].is_null());
        assert_eq!(mother["accessToken"], "OLD_AT_PLACEHOLDER");
        assert_eq!(
            mother["ownerAccounts"][0]["password"],
            "NEW_PASS_PLACEHOLDER"
        );
        assert_eq!(mother["ownerAccounts"][0]["totp"], "NEW_TOTP_PLACEHOLDER");
    }

    #[test]
    fn owner_dedupe_trims_case_and_preserves_existing_relations_and_credentials() {
        let mut mother = json!({
            "email": "owner@example.invalid",
            "ownerAccounts": [{
                "email": " Owner@Example.Invalid ",
                "password": "OLD_PASS_PLACEHOLDER",
                "refreshToken": "OLD_RT_PLACEHOLDER",
                "totp": "OLD_TOTP_PLACEHOLDER"
            }],
            "members": [{
                "email": "member@example.invalid",
                "role": "standard-user"
            }],
            "seatClaims": [{ "email": "claim@example.invalid" }]
        });
        merge_imported_mother(
            &mut mother,
            &json!({
                "email": "OWNER@example.invalid",
                "idToken": "NEW_ID_PLACEHOLDER",
                "primaryOwnerEmail": " owner@example.invalid "
            }),
        );
        assert_eq!(mother["ownerAccounts"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            mother["ownerAccounts"][0]["password"],
            "OLD_PASS_PLACEHOLDER"
        );
        assert_eq!(
            mother["ownerAccounts"][0]["refreshToken"],
            "OLD_RT_PLACEHOLDER"
        );
        assert_eq!(mother["ownerAccounts"][0]["totp"], "OLD_TOTP_PLACEHOLDER");
        assert_eq!(mother["ownerAccounts"][0]["idToken"], "NEW_ID_PLACEHOLDER");
        assert_eq!(mother["members"][0]["email"], "member@example.invalid");
        assert_eq!(mother["seatClaims"][0]["email"], "claim@example.invalid");
    }

    #[test]
    fn onboard_merge_keeps_optional_credentials_when_login_omits_them() {
        let mut mother = json!({
            "email": "owner@example.invalid",
            "accessToken": "OLD_AT_PLACEHOLDER",
            "refreshToken": "OLD_RT_PLACEHOLDER",
            "idToken": "OLD_ID_PLACEHOLDER",
            "members": [{ "email": "member@example.invalid" }]
        });
        merge_onboarded_record(
            &mut mother,
            &json!({
                "email": "owner@example.invalid",
                "accessToken": "NEW_AT_PLACEHOLDER",
                "refreshToken": "",
                "idToken": "",
                "planType": "team"
            }),
        );
        assert_eq!(mother["accessToken"], "NEW_AT_PLACEHOLDER");
        assert_eq!(mother["refreshToken"], "OLD_RT_PLACEHOLDER");
        assert_eq!(mother["idToken"], "OLD_ID_PLACEHOLDER");
        assert_eq!(mother["planType"], "team");
        assert_eq!(mother["members"][0]["email"], "member@example.invalid");
    }

    #[test]
    fn imported_credentials_remain_in_state_and_are_removed_from_public_view() {
        let child = child_from_imported_account(&json!({
            "email": "child@example.invalid",
            "password": "SECRET_PASSWORD",
            "totp": "SECRET_TOTP",
            "accessToken": "SECRET_AT",
            "refreshToken": "SECRET_RT",
            "idToken": "SECRET_ID"
        }));
        assert_eq!(child["password"], "SECRET_PASSWORD");
        assert_eq!(child["accessToken"], "SECRET_AT");

        let public = model::public_child(&child, None);
        let serialized = public.to_string();
        for secret in [
            "SECRET_PASSWORD",
            "SECRET_TOTP",
            "SECRET_AT",
            "SECRET_RT",
            "SECRET_ID",
        ] {
            assert!(!serialized.contains(secret), "public view leaked {secret}");
        }
        assert_eq!(public["credentialsStatus"]["hasAccessToken"], true);
        assert_eq!(public["credentialsStatus"]["hasRefreshToken"], true);
        assert_eq!(public["credentialsStatus"]["hasPassword"], true);
    }
}
