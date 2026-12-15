//! Team 管理账号的成员查询与移除
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::{
    PluginFault,
    call::host::{AccountHttpRequest, HttpRequest},
    client::HostClient,
};
use crate::{detail, eligible, host::fault, plans, recovery};
use serde::Deserialize;
use serde_json::{Value, json};

const PAGE_SIZE: u64 = 25;

fn is_team(account: &Value) -> bool {
    eligible(account) && account["planType"].as_str().is_some_and(plans::team)
}

// 上游成员目录可能把身份放在 id、user_id 或 account_user_id，三处必须一致处理，
// 否则列表能显示、移除时却找不到目标。
fn member_field<'a>(member: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| member[*key].as_str().filter(|text| !text.is_empty()))
}

fn member_identity(member: &Value) -> Option<&str> {
    member_field(member, &["id", "user_id", "account_user_id"])
}

fn member_email(member: &Value) -> Option<&str> {
    member_field(member, &["email", "email_address"])
}

fn member_deactivated(member: &Value) -> bool {
    ["deactivated_time", "deactivatedTime"].iter().any(|key| {
        let value = &member[*key];
        !value.is_null() && value.as_str().is_none_or(|text| !text.is_empty())
    })
}

fn member_active(member: &Value) -> bool {
    !member_deactivated(member)
}

// 角色写法在不同 Team 响应里不一致（空格、下划线、大小写），先归一化再判断，
// 避免 "account owner" 这类写法绕过所有者保护。
fn protected_role(role: &str) -> bool {
    let normalized = role.to_ascii_lowercase().replace([' ', '_', '\t'], "-");
    normalized
        .split('-')
        .any(|part| part == "owner" || part == "admin")
}

pub(crate) fn accounts(source: &[Value]) -> Value {
    let rows: Vec<_> = source
        .iter()
        .filter(|account| is_team(account))
        .map(|account| {
            json!({"id": account["id"], "name": account["name"], "email": account["email"],
            "workspaceId": account["accountId"], "enabled": account["enabled"] == true})
        })
        .collect();
    json!({"accounts": rows})
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MembersQuery {
    account_id: String,
    offset: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemoveMemberQuery {
    account_id: String,
    member_id: String,
    confirmation: String,
}

fn member_url(workspace: &str, offset: u64) -> Result<String, PluginFault> {
    if workspace.is_empty()
        || workspace.len() > 128
        || !workspace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        || offset > 20_000
        || !offset.is_multiple_of(PAGE_SIZE)
    {
        return Err(fault("工作区或成员分页参数无效"));
    }
    Ok(format!(
        "https://chatgpt.com/backend-api/accounts/{workspace}/users?offset={offset}&limit={PAGE_SIZE}&query="
    ))
}

fn member_page(body: &[u8], offset: u64) -> Result<Value, PluginFault> {
    let data: Value = serde_json::from_slice(body).map_err(|_| fault("成员目录不是有效 JSON"))?;
    let items = data["items"]
        .as_array()
        .filter(|items| items.len() as u64 <= PAGE_SIZE)
        .ok_or_else(|| fault("成员目录格式无效"))?;
    let members = items
        .iter()
        .map(|member| {
            let id = member_identity(member);
            let email = member_email(member);
            if id.is_none() && email.is_none() {
                return Err(fault("成员目录缺少成员标识"));
            }
            Ok(json!({"id":id,"email":email,"name":member_field(member, &["name", "full_name"]),
            "role":member_field(member, &["role"]),"seatType":member_field(member, &["seat_type", "seatType"]),
            "deactivated": member_deactivated(member)}))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let count = items.len() as u64;
    let total = data["total"]
        .as_u64()
        .or_else(|| data["total"].as_str()?.parse().ok());
    if total.is_some_and(|total| offset + count < total) && (count < PAGE_SIZE || offset == 20_000)
    {
        return Err(fault("成员目录分页不完整，请刷新后重试"));
    }
    let has_more =
        count == PAGE_SIZE && offset < 20_000 && total.is_none_or(|total| offset + count < total);
    Ok(json!({"members":members,"hasMore":has_more,"pageSize":PAGE_SIZE}))
}

async fn team_context(
    host: &HostClient,
    account_id: &str,
) -> Result<(Value, String, String, u64), PluginFault> {
    let account = detail(host, account_id).await?;
    if !is_team(&account)
        || account["enabled"] != true
        || account["outboundProxyEndpoint"]
            .as_str()
            .is_none_or(str::is_empty)
    {
        return Err(fault("请选择已启用、已绑定固定代理的 Team 管理账号"));
    }
    let workspace = account["accountId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| fault("Team 工作区标识缺失"))?
        .to_owned();
    let credential = recovery::credential(host, account_id).await?;
    if account["_credentialRevision"].as_u64() != Some(credential.credential_revision)
        || credential.facts.upstream_account_id.as_deref() != Some(workspace.as_str())
    {
        return Err(fault("Team 账号凭据版本或工作区未确认"));
    }
    let tokens = recovery::tokens(&credential);
    let plan = recovery::validate_rt_replacement(&tokens, &account)
        .map_err(|_| fault("Team 授权身份、工作区或有效期未确认，请核对 RS 原账号"))?;
    if !plan.as_deref().is_some_and(plans::team) {
        return Err(fault("已保存授权不是 Team 套餐"));
    }
    let access = tokens["access_token"]
        .as_str()
        .ok_or_else(|| fault("缺少 Team 访问令牌"))?
        .to_owned();
    Ok((account, workspace, access, credential.credential_revision))
}

fn team_headers(
    access: &str,
    workspace: &str,
    target_path: &str,
    target_route: &str,
) -> Vec<(String, Vec<u8>)> {
    vec![
        (
            "authorization".into(),
            format!("Bearer {access}").into_bytes(),
        ),
        ("accept".into(), b"application/json".to_vec()),
        ("chatgpt-account-id".into(), workspace.as_bytes().to_vec()),
        (
            "x-openai-target-path".into(),
            target_path.as_bytes().to_vec(),
        ),
        (
            "x-openai-target-route".into(),
            target_route.as_bytes().to_vec(),
        ),
    ]
}

pub(crate) async fn members(host: &HostClient, payload: &[u8]) -> Result<Value, PluginFault> {
    let request: MembersQuery =
        serde_json::from_slice(payload).map_err(|_| fault("成员查询格式无效"))?;
    if request.account_id.trim().is_empty() || request.account_id.len() > 128 {
        return Err(fault("账号 ID 无效"));
    }
    let (_, workspace, access, credential_revision) =
        team_context(host, &request.account_id).await?;
    let url = member_url(&workspace, request.offset)?;
    let upstream_path = format!("/backend-api/accounts/{workspace}/users");
    let mut response = host
        .account_http(
            AccountHttpRequest {
                account_id: request.account_id,
                credential_revision,
                request: HttpRequest {
                    method: "GET".into(),
                    url,
                    headers: team_headers(
                        &access,
                        &workspace,
                        &upstream_path,
                        "/backend-api/accounts/{account_id}/users",
                    ),
                },
            },
            vec![],
        )
        .await
        .map_err(|_| fault("Team 成员查询未完成，请检查 RS 账号及固定代理"))?;
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let _ = response.body.close().await;
        return Err(fault(&format!(
            "Team 成员查询失败（HTTP {status}），请核对管理权限或授权"
        )));
    }
    let body = response
        .body
        .collect(512 * 1024)
        .await
        .map_err(|_| fault("Team 成员响应读取失败"))?;
    member_page(&body, request.offset)
}

pub(crate) async fn remove_member(host: &HostClient, payload: &[u8]) -> Result<Value, PluginFault> {
    let request = validate_remove_request(payload)?;
    let (account, workspace, access, credential_revision) =
        team_context(host, &request.account_id).await?;
    let mut offset = 0;
    let mut target = None;
    let mut active_count = 0_u64;
    loop {
        let url = member_url(&workspace, offset)?;
        let path = format!("/backend-api/accounts/{workspace}/users");
        let mut response = host
            .account_http(
                AccountHttpRequest {
                    account_id: request.account_id.clone(),
                    credential_revision,
                    request: HttpRequest {
                        method: "GET".into(),
                        url,
                        headers: team_headers(
                            &access,
                            &workspace,
                            &path,
                            "/backend-api/accounts/{account_id}/users",
                        ),
                    },
                },
                vec![],
            )
            .await
            .map_err(|_| fault("Team 成员目录读取失败，未执行移除"))?;
        if !(200..300).contains(&response.status) {
            let status = response.status;
            let _ = response.body.close().await;
            return Err(fault(&format!(
                "Team 成员目录读取失败（HTTP {status}），未执行移除"
            )));
        }
        let body = response
            .body
            .collect(512 * 1024)
            .await
            .map_err(|_| fault("Team 成员目录读取失败，未执行移除"))?;
        let page: Value = serde_json::from_slice(&body)
            .map_err(|_| fault("Team 成员目录格式无效，未执行移除"))?;
        let items = page["items"]
            .as_array()
            .filter(|items| items.len() as u64 <= PAGE_SIZE)
            .ok_or_else(|| fault("Team 成员目录格式无效，未执行移除"))?;
        for member in items {
            // 与列表页同一口径：没有任何身份的条目说明目录不可信，不能拿它凑“仍有其他成员”。
            let identity = member_identity(member);
            if identity.is_none() && member_email(member).is_none() {
                return Err(fault("Team 成员目录格式无效，未执行移除"));
            }
            if member_active(member) {
                active_count += 1;
            }
            // 只按列表页展示的那个身份匹配，命中多条时无法确定目标，拒绝执行。
            if identity == Some(request.member_id.as_str()) {
                if target.is_some() {
                    return Err(fault("Team 成员标识不唯一，未执行移除"));
                }
                target = Some(member.clone());
            }
        }
        let count = items.len() as u64;
        let total = page["total"]
            .as_u64()
            .or_else(|| page["total"].as_str().and_then(|value| value.parse().ok()));
        if count < PAGE_SIZE || count == 0 || total.is_some_and(|total| offset + count >= total) {
            break;
        }
        offset += count;
        if offset > 20_000 {
            return Err(fault("Team 成员目录过大，未执行移除"));
        }
    }
    let target = target.ok_or_else(|| fault("指定成员不在 Team 中，未执行移除"))?;
    let member_id = removal_guard(&account, &target, active_count)?;
    let path = format!("/backend-api/accounts/{workspace}/users/{member_id}");
    let response = host
        .account_http(
            AccountHttpRequest {
                account_id: request.account_id,
                credential_revision,
                request: HttpRequest {
                    method: "DELETE".into(),
                    url: format!("https://chatgpt.com{path}"),
                    headers: team_headers(
                        &access,
                        &workspace,
                        &path,
                        "/backend-api/accounts/{account_id}/users/{user_id}",
                    ),
                },
            },
            vec![],
        )
        .await
        .map_err(|_| fault("Team 成员移除请求未完成，请人工核对远端成员列表"))?;
    let status = response.status;
    let body = response
        .body
        .collect(128 * 1024)
        .await
        .map_err(|_| fault("Team 成员移除回执读取失败，请人工核对远端成员列表"))?;
    if !(200..300).contains(&status) {
        return Err(fault(&format!(
            "Team 成员移除失败（HTTP {status}），请人工核对远端成员列表"
        )));
    }
    let payload: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| fault("Team 成员移除回执格式无效，请人工核对远端成员列表"))?
    };
    if !payload.is_object() {
        return Err(fault("Team 成员移除回执格式无效，请人工核对远端成员列表"));
    }
    if payload.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(fault("Team 成员移除回执失败，请人工核对远端成员列表"));
    }
    Ok(
        json!({"ok":true,"accountId":account["id"],"workspaceId":workspace,"memberId":member_id,"status":status}),
    )
}

fn removal_guard<'a>(
    account: &Value,
    target: &'a Value,
    active_count: u64,
) -> Result<&'a str, PluginFault> {
    let role = member_field(target, &["role"]).unwrap_or_default();
    if protected_role(role) {
        return Err(fault("管理员账号不通过此入口移除，请由管理员处理"));
    }
    let admin_email = account["email"].as_str().unwrap_or_default();
    let admin_user = account["userId"].as_str().unwrap_or_default();
    let same_email = member_email(target)
        .is_some_and(|email| !admin_email.is_empty() && email.eq_ignore_ascii_case(admin_email));
    let same_user = !admin_user.is_empty()
        && ["id", "user_id", "account_user_id"]
            .iter()
            .any(|key| member_field(target, &[*key]) == Some(admin_user));
    if same_email || same_user {
        return Err(fault("管理员账号不通过此入口移除，请由管理员处理"));
    }
    if active_count <= 1 {
        return Err(fault("Team 至少保留一个有效成员，未执行移除"));
    }
    member_identity(target).ok_or_else(|| fault("成员 ID 缺失，未执行移除"))
}

fn validate_remove_request(payload: &[u8]) -> Result<RemoveMemberQuery, PluginFault> {
    let request: RemoveMemberQuery =
        serde_json::from_slice(payload).map_err(|_| fault("移除成员请求格式无效"))?;
    if request.confirmation != "remove_team_member"
        || request.account_id.trim().is_empty()
        || request.account_id.len() > 128
        || !removable_member_id(&request.member_id)
    {
        return Err(fault("请明确确认移除指定 Team 成员"));
    }
    Ok(request)
}

// 成员 ID 会拼进上游 DELETE 路径，只接受不含路径和查询分隔符的标识。
fn removable_member_id(member_id: &str) -> bool {
    !member_id.is_empty()
        && member_id.len() <= 256
        && member_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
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
    fn team_accounts_project_only_directory_fields() {
        let team = json!({"provider":"openai","authenticationKind":"oauth","id":"acct_team",
            "planType":"team","accountId":"workspace","accessToken":"private","notes":"private"});
        let mut free = team.clone();
        free["planType"] = json!("free");
        let result = accounts(&[team, free]);
        assert_eq!(result["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(result["accounts"][0]["workspaceId"], "workspace");
        assert!(!result.to_string().contains("private"));
    }

    #[test]
    fn member_query_rejects_path_overrides_and_invalid_offsets() {
        assert!(
            member_url("workspace-1", 25)
                .unwrap()
                .ends_with("offset=25&limit=25&query=")
        );
        for workspace in ["", "../other", "other?query=value", "other%2fpath"] {
            assert!(member_url(workspace, 0).is_err());
        }
        assert!(member_url("workspace", 1).is_err());
        assert!(
            serde_json::from_value::<MembersQuery>(
                json!({"accountId":"acct_team","offset":0,"url":"https://example.com"})
            )
            .is_err()
        );
    }

    #[test]
    fn member_page_rejects_semantic_errors_and_drops_unneeded_data() {
        assert!(member_page(br#"{"error":"forbidden"}"#, 0).is_err());
        assert!(member_page(br#"{"items":[{}]}"#, 0).is_err());
        assert!(member_page(br#"{"items":[],"total":25}"#, 0).is_err());
        let result = member_page(br#"{"items":[{"user_id":"member","email_address":"member@example.com","token":"private"}]}"#, 0).unwrap();
        assert_eq!(result["members"][0]["id"], "member");
        assert_eq!(result["hasMore"], false);
        assert!(!result.to_string().contains("private"));
    }

    #[test]
    fn remove_member_request_rejects_unknown_fields() {
        assert!(validate_remove_request(br#"{"accountId":"acct_team","memberId":"member","confirmation":"remove_team_member"}"#).is_ok());
        assert!(
            validate_remove_request(
                br#"{"accountId":"acct_team","memberId":"member","confirmation":"yes"}"#
            )
            .is_err()
        );
        assert!(validate_remove_request(br#"{"accountId":"acct_team","memberId":"member","confirmation":"remove_team_member","remoteUrl":"https://example.com"}"#).is_err());
    }

    #[test]
    fn remove_member_request_requires_confirmation_and_identifiers() {
        assert!(
            validate_remove_request(
                br#"{"accountId":" ","memberId":"member","confirmation":"remove_team_member"}"#
            )
            .is_err()
        );
        assert!(
            validate_remove_request(
                br#"{"accountId":"acct_team","memberId":" ","confirmation":"remove_team_member"}"#
            )
            .is_err()
        );
        assert!(
            validate_remove_request(
                br#"{"accountId":"acct_team","confirmation":"remove_team_member"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn removal_guard_blocks_owner_roles_after_normalization() {
        let account =
            json!({"id":"acct_team","email":"owner@example.invalid","userId":"user-admin"});
        for role in [
            "owner",
            "Owner",
            "account-owner",
            "account_owner",
            "account owner",
            "team_owner",
            "admin",
            "Admin",
        ] {
            let target = json!({"id":"member","role":role});
            assert!(
                removal_guard(&account, &target, 3).is_err(),
                "role {role} must be protected"
            );
        }
        let normal = json!({"id":"member","role":"member"});
        assert_eq!(removal_guard(&account, &normal, 3).unwrap(), "member");
    }

    #[test]
    fn removal_guard_blocks_admin_email_and_user_id() {
        let account = json!({"email":"owner@example.invalid","userId":"user-admin"});
        assert!(
            removal_guard(
                &account,
                &json!({"id":"member","email":"OWNER@example.invalid","role":"member"}),
                3
            )
            .is_err()
        );
        assert!(
            removal_guard(
                &account,
                &json!({"account_user_id":"user-admin","role":"member"}),
                3
            )
            .is_err()
        );
    }

    #[test]
    fn removal_guard_requires_another_active_member() {
        let account = json!({"email":"owner@example.invalid","userId":"user-admin"});
        let target = json!({"id":"member","role":"member"});
        assert!(removal_guard(&account, &target, 1).is_err());
        assert!(removal_guard(&account, &target, 2).is_ok());
    }

    #[test]
    fn removal_guard_accepts_account_user_id_and_requires_directory_identity() {
        let account = json!({"email":"owner@example.invalid","userId":"user-admin"});
        let target = json!({"account_user_id":"member-2","role":"member"});
        assert_eq!(removal_guard(&account, &target, 3).unwrap(), "member-2");
        assert!(removal_guard(&account, &json!({"role":"member"}), 3).is_err());
        // 同时带 id 与 account_user_id 时以 id 为准，与列表页展示的身份一致。
        let both = json!({"id":"member-3","account_user_id":"member-3__workspace"});
        assert_eq!(member_identity(&both), Some("member-3"));
    }

    #[test]
    fn remove_member_request_rejects_path_and_query_separators() {
        for member_id in [
            "../other",
            "member/other",
            "member?x=1",
            "member%2f",
            "member id",
            "",
        ] {
            let payload = json!({"accountId":"acct_team","memberId":member_id,
                "confirmation":"remove_team_member"});
            assert!(
                validate_remove_request(payload.to_string().as_bytes()).is_err(),
                "member id {member_id:?} must be rejected"
            );
        }
        assert!(removable_member_id("user-Abc_123"));
    }

    #[test]
    fn active_member_count_ignores_deactivated_entries() {
        let members = [
            json!({"id":"member-a"}),
            json!({"id":"member-b","deactivated_time":"2026-01-01T00:00:00Z"}),
            json!({"id":"member-c","deactivatedTime":""}),
        ];
        assert_eq!(
            members
                .iter()
                .filter(|member| member_active(member))
                .count(),
            2
        );
    }
}
