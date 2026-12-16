//! 验证附加出口的权限、读写信封、错误机器码和脱敏账号视图

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use gateway_admin::{
    model::{
        AdminError as ServiceError, Revision,
        accounts::{AccountCapacity, AccountPageItem, AccountRecord},
        auth::{AdminPrincipal, AdminRequestContext},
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

const MEMBER_URL: &str = "http://CaseUser:Wire-Secret_~@127.0.0.1:30001/";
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
            "account egress",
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
        return Err(AdminStoreError::egress(
            "account egress",
            EgressRejection::AccountNotFound,
        ));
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
        return Err(AdminStoreError::egress("account egress", *rejection));
    }
    match command.idempotency_key.as_str() {
        "account_not_found" => Err(AdminStoreError::egress(
            "account egress",
            EgressRejection::AccountNotFound,
        )),
        "egress_lock_timeout" => Err(AdminStoreError::egress(
            "account egress",
            EgressRejection::LockTimeout,
        )),
        "invalid-fixture" => Err(AdminStoreError::egress(
            "account egress",
            EgressRejection::InvalidRequest,
        )
        .with_source(std::io::Error::other("egress fixture diagnostic"))),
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
    let response = respond(fixture, request).await;
    let status = response.status();
    let value: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    (status, value)
}

async fn respond(fixture: &AdminTestFixture, request: Request<Body>) -> axum::response::Response {
    gateway_api::admin::router::<AdminTestState>()
        .with_state(fixture.state())
        .oneshot(request)
        .await
        .unwrap()
}

async fn response_bytes(response: axum::response::Response) -> axum::body::Bytes {
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    assert!(!String::from_utf8_lossy(&body).contains("Wire-Secret_~"));
    body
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
    assert_eq!(
        body,
        json!({"code":40901,"message":"egress_settings_revision_conflict","data":null})
    );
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
        assert_eq!(body, json!({"code":40401,"message":expected,"data":null}));
    }
    let (status, body) = send(
        &fixture,
        COMMIT,
        Some(payload("egress_lock_timeout")),
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({"code":50301,"message":"egress_lock_timeout","data":null})
    );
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
        assert_eq!(
            error,
            json!({"code":40001,"message":"egress_invalid_request","data":null})
        );
    }
    for url in [
        MEMBER_URL.trim_end_matches('/'),
        "http://CaseUser:Wire-Secret_~@localhost:30001/",
        "http://127.0.0.1:30001/",
    ] {
        let mut body = payload("wire-commit");
        body["add"][0]["proxyUrl"] = json!(url);
        let (status, error) = send(&fixture, COMMIT, Some(body), SESSION).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            error,
            json!({"code":40001,"message":"egress_url_not_canonical","data":null})
        );
    }
    let mut body = payload("wire-commit");
    body["add"][0]["proxyUrl"] = json!("X".repeat(64 * 1024));
    let (status, error) = send(&fixture, COMMIT, Some(body), SESSION).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error,
        json!({"code":40001,"message":"egress_invalid_request","data":null})
    );
    let (status, body) = send(&fixture, &format!("{ACCOUNTS}?limit=201"), None, SESSION).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        json!({"code":40001,"message":"egress_invalid_request","data":null})
    );
}

fn account_fixture(proxy: &OutboundProxy) -> AccountPageItem {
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
    AccountPageItem {
        outbound_proxy_summary: None,
        platform_icon: None,
        account: AccountRecord {
            quota_paused: false,
            quota_settings: Default::default(),
            auto_use_quota_credits: false,
            supplier: None,
            manual_starts_at: None,
            manual_expires_at: None,
            scheduling_ends_at: None,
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
        model_cooldowns: Vec::new(),
    }
}

#[tokio::test]
async fn account_list_and_detail_render_the_same_endpoint_as_the_canonical_proxy() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let proxy = OutboundProxy::parse(MEMBER_URL).unwrap();
    *fixture.account.lock().unwrap() = Some(account_fixture(&proxy));
    for (declared, enabled, blocked) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let expected_endpoints = if declared {
            json!([proxy.endpoint()])
        } else {
            json!([])
        };
        {
            let mut account = fixture.account.lock().unwrap();
            let account = &mut account.as_mut().unwrap().account;
            account.egress_declared = declared;
            account.outbound_proxy_enabled = enabled;
            account.egress_endpoints = if declared {
                vec![proxy.dial_endpoint()]
            } else {
                vec![]
            };
        }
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
            assert_eq!(output["egressPrimaryBlocked"], blocked);
            assert_eq!(output["outboundEgressEndpoints"], expected_endpoints);
        }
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

fn post(uri: &str, content_type: Option<&str>, body: String) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("x-request-id", "req_egress_body")
        .header("cookie", "cpr_session=valid-session");
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    request.body(Body::from(body)).unwrap()
}

#[tokio::test]
async fn both_writes_reject_bad_json_and_content_type_and_enforce_exact_body_limit() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (uri, valid) in [
        (COMMIT, payload("wire-commit")),
        (
            SETTINGS,
            json!({"expectedRevision":2,"routingEnabled":true}),
        ),
    ] {
        let valid = valid.to_string();
        for (content_type, body) in [
            (Some("application/json"), "{"),
            (None, valid.as_str()),
            (Some("text/plain"), valid.as_str()),
        ] {
            let response = respond(&fixture, post(uri, content_type, body.to_owned())).await;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                response_bytes(response).await.as_ref(),
                br#"{"code":40001,"message":"egress_invalid_request","data":null}"#
            );
        }
        for (size, status) in [
            (65_536, StatusCode::OK),
            (65_537, StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let body = format!("{valid}{}", " ".repeat(size - valid.len()));
            let response = respond(&fixture, post(uri, Some("application/json"), body)).await;
            assert_eq!(response.status(), status, "{uri} {size}");
            let body: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
            if size == 65_536 {
                assert_eq!(body["code"], 200);
            } else {
                assert_eq!(
                    body,
                    json!({"code":40001,"message":"egress_invalid_request","data":null})
                );
            }
        }
    }
}

#[tokio::test]
async fn plugin_principal_cannot_write_egress_and_receives_the_standard_forbidden_body() {
    let fixture = AdminTestFixture::new().await;
    for (uri, valid) in [
        (COMMIT, payload("wire-commit")),
        (
            SETTINGS,
            json!({"expectedRevision":2,"routingEnabled":true}),
        ),
    ] {
        let mut request = post(uri, Some("application/json"), valid.to_string());
        request.extensions_mut().insert(AdminRequestContext {
            principal: AdminPrincipal::Plugin {
                instance_id: "egress-test-plugin".to_owned(),
            },
            request_id: "req_egress_plugin".to_owned(),
        });
        let response = respond(&fixture, request).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_bytes(response).await.as_ref(),
            r#"{"code":40301,"message":"无权访问","data":null}"#.as_bytes()
        );
    }
}

#[tokio::test]
async fn route_not_found_and_business_not_found_have_distinct_messages() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (status, body) = send(
        &fixture,
        "/api/admin/accounts/egress/unknown",
        None,
        SESSION,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({"code":40401,"message":"管理接口不存在","data":null})
    );
}

#[tokio::test]
async fn account_update_returns_the_reserved_endpoint_wire_error() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let member = OutboundProxy::parse(MEMBER_URL).unwrap();
    *fixture.account.lock().unwrap() = Some(account_fixture(&member));
    let body = json!({"accountId":"acct_egress","enabled":true,"concurrencyLimit":null,
        "weight":1,"groupIds":[],"outboundProxyUrl":"http://0x0:30002/"});
    let response = respond(
        &fixture,
        post(
            "/api/admin/accounts/update",
            Some("application/json"),
            body.to_string(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response_bytes(response).await.as_ref(),
        br#"{"code":40901,"message":"egress_endpoint_reserved","data":null}"#
    );
}

#[tokio::test]
async fn invalid_egress_errors_preserve_the_store_diagnostic_outside_the_body() {
    use std::error::Error as _;
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let response = respond(
        &fixture,
        post(
            COMMIT,
            Some("application/json"),
            payload("invalid-fixture").to_string(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let diagnostic = response.extensions().get::<ServiceError>().unwrap();
    assert!(
        std::iter::successors(diagnostic.source(), |&error| error.source())
            .any(|error| error.to_string().contains("egress fixture diagnostic"))
    );
    assert_eq!(
        response_bytes(response).await.as_ref(),
        br#"{"code":40001,"message":"egress_invalid_request","data":null}"#
    );
}
