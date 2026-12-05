//! 验证附加出口的权限、读写信封、错误机器码和脱敏账号视图

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use gateway_admin::{
    model::{
        Revision,
        accounts::{AccountCapacity, AccountPageItem, AccountRecord},
    },
    ports::store::*,
};
use gateway_core::{
    account::{
        AccountStatusFacts, CredentialState, OutboundProxy, QuotaState, resolve_account_status,
    },
    routing::ProviderKind,
};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{AdminTestFixture, AdminTestState};

const MEMBER_URL: &str = "http://CaseUser:Wire%40Secret@127.0.0.1:30001/";
const MEMBER_ENDPOINT: &str = "http://127.0.0.1:30001/";
const COMMIT: &str = "/api/admin/accounts/egress/commit";
const SETTINGS: &str = "/api/admin/accounts/egress/settings";
const ACCOUNTS: &str = "/api/admin/accounts/egress/accounts";

const CONFLICTS: &[(EgressRejection, &str)] = &[
    (
        EgressRejection::IdempotencyConflict,
        "egress_idempotency_conflict",
    ),
    (EgressRejection::WritesDisabled, "egress_writes_disabled"),
    (
        EgressRejection::UnsupportedAccount,
        "egress_unsupported_account",
    ),
    (
        EgressRejection::AccountPredatesActivation,
        "egress_account_predates_activation",
    ),
    (EgressRejection::PrimaryChanged, "egress_primary_changed"),
    (
        EgressRejection::PrimaryUnavailable,
        "egress_primary_unavailable",
    ),
    (EgressRejection::GroupChanged, "egress_group_changed"),
    (EgressRejection::PlanChanged, "egress_plan_changed"),
    (
        EgressRejection::EndpointConflict,
        "egress_endpoint_conflict",
    ),
    (EgressRejection::GroupFull, "egress_group_full"),
];

pub(super) fn fake_settings() -> EgressSettings {
    EgressSettings {
        activated_at: Some(chrono::Utc::now()),
        group_writes_enabled: true,
        routing_enabled: false,
        revision: Revision::new(2).unwrap(),
    }
}

pub(super) fn fake_update_settings(
    command: UpdateEgressSettings,
) -> AdminStoreResult<(EgressSettings, Revision)> {
    let mut settings = fake_settings();
    if command.expected_revision != settings.revision.get() {
        return Err(AdminStoreError::egress(
            EgressRejection::SettingsRevisionConflict,
        ));
    }
    settings.revision = Revision::new(3).unwrap();
    settings.group_writes_enabled = command
        .group_writes_enabled
        .unwrap_or(settings.group_writes_enabled);
    settings.routing_enabled = command.routing_enabled.unwrap_or(settings.routing_enabled);
    Ok((settings, Revision::new(18).unwrap()))
}

pub(super) fn fake_accounts(query: EgressAccountsQuery) -> AdminStoreResult<EgressAccountsPage> {
    let settings = fake_settings();
    if query.account_id.as_deref() == Some("acct_absent") {
        return Err(AdminStoreError::egress(EgressRejection::AccountNotFound));
    }
    Ok(EgressAccountsPage {
        items: Vec::new(),
        next_after_id: None,
        activated_at: settings.activated_at,
        group_writes_enabled: settings.group_writes_enabled,
        routing_enabled: settings.routing_enabled,
    })
}

pub(super) fn fake_commit(command: EgressCommit) -> AdminStoreResult<EgressReceipt> {
    if let Some((rejection, _)) = CONFLICTS
        .iter()
        .find(|(_, code)| *code == command.idempotency_key)
    {
        return Err(AdminStoreError::egress(*rejection));
    }
    match command.idempotency_key.as_str() {
        "account_not_found" => Err(AdminStoreError::egress(EgressRejection::AccountNotFound)),
        "egress_lock_timeout" => Err(AdminStoreError::egress(EgressRejection::LockTimeout)),
        key => Ok(fake_receipt(key)),
    }
}

pub(super) fn fake_receipt(key: &str) -> EgressReceipt {
    EgressReceipt {
        account_id: "acct_egress".to_owned(),
        idempotency_key: key.to_owned(),
        replayed: false,
        config_revision: Revision::new(17).unwrap(),
        members: vec![EgressMemberReceipt {
            position: 1,
            endpoint: MEMBER_ENDPOINT.to_owned(),
            url_sha256: "1".repeat(64),
        }],
    }
}

fn payload(key: &str) -> Value {
    json!({"accountId":"acct_egress", "idempotencyKey":key, "expected": {
        "outboundProxyId":"proxy_wire", "primaryUrlSha256":"2".repeat(64), "planType":"pro", "members":[]
    }, "add":[{"position":1,"proxyUrl":MEMBER_URL}]})
}

async fn send(
    fixture: &AdminTestFixture,
    uri: &str,
    body: Option<Value>,
    auth: Option<(&str, &str)>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .uri(uri)
        .header("x-request-id", "req_egress_wire");
    if let Some((name, value)) = auth {
        request = request.header(name, value);
    }
    let request = match body {
        Some(body) => request
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = gateway_api::admin::accounts::router::<AdminTestState>()
        .with_state(fixture.state())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert!(!String::from_utf8_lossy(&body).contains("Wire%40Secret"));
    (status, value)
}

const SESSION: Option<(&str, &str)> = Some(("cookie", "cpr_session=valid-session"));

#[tokio::test]
async fn egress_routes_require_admin_and_return_numeric_success_envelopes() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let key = format!("admin-{}", "a".repeat(64));
    fixture.auth.set_api_key(&key);
    assert_eq!(
        send(&fixture, SETTINGS, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, invalid) = send(
        &fixture,
        SETTINGS,
        None,
        Some(("x-api-key", "invalid-egress-key")),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(invalid["code"], 40103);

    let (status, settings) = send(&fixture, SETTINGS, None, SESSION).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["code"], 200);
    assert_eq!(settings["data"]["revision"], 2);
    let (status, page) = send(&fixture, ACCOUNTS, None, SESSION).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["data"]["items"], json!([]));
    assert_eq!(page["data"]["routingEnabled"], false);
    let (status, committed) = send(
        &fixture,
        COMMIT,
        Some(payload("wire-commit")),
        Some(("x-api-key", &key)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(committed["data"]["members"][0]["endpoint"], MEMBER_ENDPOINT);
    assert_eq!(committed["data"]["members"][0]["urlSha256"], "1".repeat(64));
    assert!(committed["data"]["members"][0].get("proxyUrl").is_none());
    let (status, receipt) = send(
        &fixture,
        &format!("{COMMIT}?idempotencyKey=wire-commit"),
        None,
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt, committed);
    let (status, update) = send(
        &fixture,
        SETTINGS,
        Some(json!({"expectedRevision":2,"groupWritesEnabled":false})),
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(update["data"]["revision"], 3);
    assert_eq!(update["data"]["groupWritesEnabled"], false);
}

#[tokio::test]
async fn egress_business_errors_keep_frozen_statuses_and_machine_codes() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (_, code) in CONFLICTS {
        let (status, body) = send(&fixture, COMMIT, Some(payload(code)), SESSION).await;
        assert_eq!(status, StatusCode::CONFLICT, "{code}");
        assert_eq!(body, json!({"code":40901, "message":code,"data":null}));
    }
    let (status, body) = send(
        &fixture,
        SETTINGS,
        Some(json!({"expectedRevision":1,"routingEnabled":true})),
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["message"], "egress_settings_revision_conflict");
    for (uri, request, expected) in [
        (
            COMMIT.to_owned(),
            Some(payload("account_not_found")),
            "account_not_found",
        ),
        (
            format!("{ACCOUNTS}?accountId=acct_absent"),
            None,
            "account_not_found",
        ),
        (
            format!("{COMMIT}?idempotencyKey=unknown-key"),
            None,
            "egress_commit_not_found",
        ),
    ] {
        let (status, body) = send(&fixture, &uri, request, SESSION).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], expected);
    }
    let (status, body) = send(
        &fixture,
        COMMIT,
        Some(payload("egress_lock_timeout")),
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["message"], "egress_lock_timeout");
}

#[tokio::test]
async fn egress_payload_limit_unknown_fields_and_noncanonical_urls_are_rejected() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (uri, mut body, key) in [
        (COMMIT, payload("wire-commit"), "expected"),
        (
            SETTINGS,
            json!({"expectedRevision":2,"routingEnabled":true}),
            "",
        ),
    ] {
        if key.is_empty() {
            body["unknown"] = json!(true);
        } else {
            body[key]["unknown"] = json!(true);
        }
        let (status, error) = send(&fixture, uri, Some(body), SESSION).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["message"], "egress_invalid_request");
    }
    for url in [
        MEMBER_URL.trim_end_matches('/'),
        "http://CaseUser:Wire%40Secret@localhost:30001/",
        "http://127.0.0.1:30001/",
    ] {
        let mut body = payload("wire-commit");
        body["add"][0]["proxyUrl"] = json!(url);
        let (status, error) = send(&fixture, COMMIT, Some(body), SESSION).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["message"], "egress_url_not_canonical");
    }
    let mut body = payload("wire-commit");
    body["add"][0]["proxyUrl"] = json!("X".repeat(64 * 1024));
    let (status, error) = send(&fixture, COMMIT, Some(body), SESSION).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["message"], "egress_invalid_request");
    let (status, body) = send(&fixture, &format!("{ACCOUNTS}?limit=201"), None, SESSION).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["message"], "egress_invalid_request");
}

#[tokio::test]
async fn account_list_and_detail_render_the_same_endpoint_as_the_canonical_proxy() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let proxy = OutboundProxy::parse(MEMBER_URL).unwrap();
    let now = chrono::Utc::now();
    let facts = AccountStatusFacts {
        quota_paused: false,
        enabled: true,
        credential_state: CredentialState::Ready,
        access_token_expires_at: None,
        quota: QuotaState::unknown(),
        cooldown: None,
        last_error_reason: None,
        last_error_message: None,
    };
    *fixture.account.lock().unwrap() = Some(AccountPageItem {
        platform_icon: None,
        account: AccountRecord {
            quota_paused: false,
            quota_settings: Default::default(),
            auto_use_quota_credits: false,
            supplier: None,
            manual_starts_at: None,
            manual_expires_at: None,
            outbound_proxy_id: Some("proxy_disabled".to_owned()),
            outbound_proxy_enabled: false,
            egress_declared: true,
            egress_endpoints: vec![proxy.dial_endpoint()],
            id: "acct_egress".to_owned(),
            provider_kind: ProviderKind::new("openai").unwrap(),
            groups: Vec::new(),
            name: "egress fixture".to_owned(),
            notes: None,
            email: None,
            upstream_user_id: None,
            upstream_account_id: None,
            plan_type: Some("pro".to_owned()),
            authentication_kind: "oauth".to_owned(),
            credential_revision: Revision::new(1).unwrap(),
            has_refresh_token: false,
            access_token_expires_at: None,
            next_refresh_at: None,
            enabled: true,
            concurrency_limit: None,
            weight: Default::default(),
            model_access: Default::default(),
            outbound_proxy: Some(OutboundProxy::parse("http://127.0.0.1:28900/").unwrap()),
            credential_state: facts.credential_state,
            credential_observed_at: now,
            quota: facts.quota,
            last_error_reason: None,
            last_error_message: None,
            created_at: now,
            updated_at: now,
        },
        capacity: AccountCapacity {
            used_slots: None,
            total_slots: None,
        },
        projection: resolve_account_status(&facts, now.into()),
        protection_rules: Vec::new(),
    });
    let (status, page) = send(&fixture, "/api/admin/accounts", None, SESSION).await;
    assert_eq!(status, StatusCode::OK);
    let (status, detail) = send(
        &fixture,
        "/api/admin/accounts/detail?accountId=acct_egress",
        None,
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for output in [&page["data"]["items"][0], &detail["data"]["account"]] {
        assert_eq!(output["egressPrimaryBlocked"], true);
        assert_eq!(output["outboundEgressEndpoints"], json!([proxy.endpoint()]));
    }
    let (status, quota) = send(
        &fixture,
        "/api/admin/accounts/quota?accountId=acct_egress",
        None,
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        quota["data"]["account"]
            .get("outboundEgressEndpoints")
            .is_none()
    );
}
