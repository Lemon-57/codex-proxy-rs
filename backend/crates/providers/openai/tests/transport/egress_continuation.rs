//! 用回环握手验证出口定位、续接复核与主出口兼容

use gateway_core::{
    account::{
        CredentialRevision, EgressGroup, EgressMember, OutboundProxy, ProviderAccount,
        ProviderAccountId,
    },
    engine::{
        AccountAttemptContext, AttemptContext, ContinuationAttempt, ModelRequestId,
        RequestAttemptContext,
        continuation::{ContinuationBinding, NativeContinuationPin, PreviousResponseId},
    },
    error::ProviderErrorKind,
    event::WebSocketPoolKind,
    lifecycle::CancellationToken,
    operation::{GenerateRequest, Operation, ProtocolPayload, ProviderSessionState},
    policy::ClientApiKeyId,
    routing::ProviderKind,
    upstream::UpstreamSendState,
};
use provider_openai::{
    credential::{
        ImportCodexOAuthCredential, ResponsesTransport,
        egress::{EgressAssignment, EgressPlanner, EgressUse},
    },
    transport::{
        CodexWebSocketPoolKey,
        client::{EgressContinuationLocator, EgressContinuationState, account_egress_key},
        websocket::PreviousResponseUnavailableReason,
    },
};
use std::{num::NonZeroU32, time::SystemTime};

use super::*;
use crate::provider::support::{
    assert_no_dial, egress_account_scope, proxy_at, reserve_egress, set_egress_members,
};
use crate::support::{MemoryAccountStore, account_policy, profile, secret};

const ACCOUNT: &str = "acct_egress_fixture";
const CONVERSATION: &str = "egress-continuation";
const RESPONSE: &str = "resp_egress_initial";
const WAIT: Duration = Duration::from_secs(5);
type Socket = tokio_tungstenite::WebSocketStream<TcpStream>;

struct Fixture {
    listener: TcpListener,
    pool: Arc<CodexWebSocketPool>,
    backend: CodexBackendClient,
    key: CodexWebSocketPoolKey,
}

impl Fixture {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let pool = Arc::new(CodexWebSocketPool::new(Duration::from_mins(55)));
        let backend = backend(&base_url).with_websocket_pool(Arc::clone(&pool));
        let key = CodexWebSocketPoolKey::new(base_url, ACCOUNT, CONVERSATION);
        Self {
            listener,
            pool,
            backend,
            key,
        }
    }

    fn owner(&self, response_id: &str) -> Option<(String, EgressContinuationState)> {
        self.pool
            .scoped_egress_locator(&self.key)
            .continuation_owner(ACCOUNT, response_id)
    }

    async fn first_turn(&self, downstream: &str) -> Socket {
        let request = request(downstream);
        let other_end = async {
            let (tcp, _) = self.listener.accept().await.unwrap();
            let mut socket = accept_codex_test_websocket(tcp).await;
            receive_payload(&mut socket).await;
            complete(&mut socket, RESPONSE).await;
            socket
        };
        let (response, socket) = timeout(WAIT, async {
            tokio::join!(self.backend.create_response(&request, context()), other_end)
        })
        .await
        .unwrap();
        assert!(response.unwrap().connection_local_continuation);
        socket
    }
}

fn backend(base_url: &str) -> CodexBackendClient {
    CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        base_url,
        test_wire_profile(),
    )
}

fn context() -> CodexRequestContext<'static> {
    request_context("req-egress-fixture", Some(ACCOUNT))
}

fn request(downstream: &str) -> CodexResponsesRequest {
    let mut body = codex_request_body("gpt-test", "be brief", Vec::new());
    body.insert("store".to_owned(), Value::Bool(false));
    let mut request = CodexResponsesRequest::from_body(body);
    request.local_conversation_id = Some(CONVERSATION.to_owned());
    request.downstream_websocket_connection_id = Some(downstream.to_owned());
    request
}

fn continuation(downstream: &str) -> CodexResponsesRequest {
    let mut request = request(downstream);
    request.set_previous_response_id(Some(RESPONSE.to_owned()));
    request.previous_response_scope = Some(PreviousResponseScope::ConnectionLocal);
    request
}

async fn receive_payload(socket: &mut Socket) {
    assert!(matches!(
        socket.next().await.unwrap().unwrap(),
        Message::Text(_)
    ));
}

async fn complete(socket: &mut Socket, response_id: &str) {
    socket
        .send(Message::Text(
            completed_websocket_response(response_id, 2, 1).into(),
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn idle_owner_matches_the_logical_connection() {
    let fixture = Fixture::new().await;
    let _socket = fixture.first_turn("idle-lane").await;
    assert_eq!(
        fixture.owner(RESPONSE),
        Some((String::new(), EgressContinuationState::Live))
    );
    assert!(
        fixture
            .pool
            .downstream_has_continuation_state(ACCOUNT, "idle-lane")
    );
    let other = CodexWebSocketPoolKey::new(
        format!("http://{}", fixture.listener.local_addr().unwrap()),
        ACCOUNT,
        "different-conversation",
    );
    assert_eq!(
        fixture
            .pool
            .scoped_egress_locator(&other)
            .continuation_owner(ACCOUNT, RESPONSE),
        None
    );
    assert_eq!(
        fixture
            .pool
            .scoped_egress_locator(&fixture.key)
            .continuation_owner("different-account", RESPONSE),
        None
    );
}

#[tokio::test]
async fn busy_owner_remains_bound_during_the_next_upload() {
    let fixture = Fixture::new().await;
    let mut socket = fixture.first_turn("busy-lane").await;
    let request = continuation("busy-lane");
    let other_end = async {
        receive_payload(&mut socket).await;
        assert_eq!(
            fixture.owner(RESPONSE),
            Some((String::new(), EgressContinuationState::Live))
        );
        assert!(
            fixture
                .pool
                .downstream_has_continuation_state(ACCOUNT, "busy-lane")
        );
        let duplicate = fixture
            .backend
            .create_response(&request, context())
            .await
            .unwrap_err();
        let CodexClientError::WebSocket(error) = duplicate else {
            panic!("expected a busy continuation")
        };
        assert_eq!(
            error.continuation_unavailable_reason(),
            Some(PreviousResponseUnavailableReason::ConnectionBusy)
        );
        complete(&mut socket, "resp_egress_busy_completed").await;
    };
    let (response, ()) = timeout(WAIT, async {
        tokio::join!(
            fixture.backend.create_response(&request, context()),
            other_end
        )
    })
    .await
    .unwrap();
    assert_eq!(
        response.unwrap().websocket_pool_decision.unwrap().kind(),
        "reuse"
    );
}

#[tokio::test]
async fn connecting_slot_has_no_response_owner() {
    let fixture = Fixture::new().await;
    let request = request("connecting-lane");
    let other_end = async {
        let (tcp, _) = fixture.listener.accept().await.unwrap();
        assert_eq!(fixture.owner(RESPONSE), None);
        assert!(
            !fixture
                .pool
                .downstream_has_continuation_state(ACCOUNT, "connecting-lane")
        );
        let mut socket = accept_codex_test_websocket(tcp).await;
        receive_payload(&mut socket).await;
        complete(&mut socket, RESPONSE).await;
        socket
    };
    let (response, _socket) = timeout(WAIT, async {
        tokio::join!(
            fixture.backend.create_response(&request, context()),
            other_end
        )
    })
    .await
    .unwrap();
    assert!(response.unwrap().connection_local_continuation);
    assert_eq!(
        fixture.owner(RESPONSE).unwrap().1,
        EgressContinuationState::Live
    );
}

#[tokio::test]
async fn lost_owner_is_visible_only_until_the_tombstone_expires() {
    let fixture = Fixture::new().await;
    drop(fixture.first_turn("lost-lane").await);
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(56)).await;
    fixture.pool.maintain_idle_connections().await;
    assert_eq!(
        fixture.owner(RESPONSE),
        Some((String::new(), EgressContinuationState::Lost))
    );
    let error = fixture
        .backend
        .create_response(&continuation("lost-lane"), context())
        .await
        .unwrap_err();
    let CodexClientError::WebSocket(error) = error else {
        panic!("expected a lost continuation")
    };
    assert_eq!(
        error.continuation_unavailable_reason(),
        Some(PreviousResponseUnavailableReason::ReusedConnectionLost)
    );
    assert!(
        !fixture
            .pool
            .downstream_has_continuation_state(ACCOUNT, "lost-lane")
    );
    tokio::time::advance(Duration::from_mins(30)).await;
    assert_eq!(fixture.owner(RESPONSE), None);
}

#[tokio::test]
async fn missing_owner_does_not_open_a_socket() {
    let fixture = Fixture::new().await;
    assert_eq!(fixture.owner(RESPONSE), None);
    let result = timeout(
        WAIT,
        fixture
            .backend
            .create_response(&continuation("unknown-lane"), context()),
    )
    .await
    .unwrap();
    let CodexClientError::WebSocket(error) = result.unwrap_err() else {
        panic!("expected a missing continuation")
    };
    assert_eq!(
        error.continuation_unavailable_reason(),
        Some(PreviousResponseUnavailableReason::FreshConnectionRequired)
    );
    assert!(
        timeout(Duration::from_millis(30), fixture.listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn exact_owner_can_be_transferred_to_another_downstream() {
    let fixture = Fixture::new().await;
    let mut socket = fixture.first_turn("old-lane").await;
    let next = continuation("new-lane");
    assert_eq!(
        fixture.owner(RESPONSE).unwrap().1,
        EgressContinuationState::Live
    );
    let other_end = async {
        receive_payload(&mut socket).await;
        complete(&mut socket, "resp_egress_new_lane").await;
    };
    let (response, ()) = timeout(WAIT, async {
        tokio::join!(fixture.backend.create_response(&next, context()), other_end)
    })
    .await
    .unwrap();
    assert_eq!(
        response.unwrap().websocket_pool_decision.unwrap().kind(),
        "reuse"
    );
    assert!(
        !fixture
            .pool
            .downstream_has_continuation_state(ACCOUNT, "old-lane")
    );
    assert!(
        fixture
            .pool
            .downstream_has_continuation_state(ACCOUNT, "new-lane")
    );
}

fn account() -> ProviderAccount {
    ProviderAccount::new(
        ProviderAccountId::new(ACCOUNT).unwrap(),
        ProviderKind::new("openai").unwrap(),
        ACCOUNT.to_owned(),
        Some(ACCOUNT.to_owned()),
        "oauth".to_owned(),
        CredentialRevision::new(1).unwrap(),
        None,
    )
}

#[tokio::test]
async fn member_owner_is_usable_without_dialing_a_member_in_cooldown() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy =
        OutboundProxy::parse(&format!("http://{}", proxy_listener.local_addr().unwrap())).unwrap();
    let member = EgressMember::new(1, proxy);
    let primary = OutboundProxy::parse("http://127.0.0.1:9").unwrap();
    let account = account()
        .with_outbound_proxy(Some(primary))
        .with_egress(EgressGroup {
            declared: true,
            members: Arc::from([member.clone()]),
        });
    let assignment = EgressAssignment::member(&member);
    let base_url = "http://127.0.0.1:9";
    let pool = Arc::new(CodexWebSocketPool::new(Duration::from_mins(55)));
    let backend = backend(base_url).with_websocket_pool(Arc::clone(&pool));
    let client = backend.for_account_egress(&account, &assignment).unwrap();
    let first = request("member-lane");
    let other_end = async {
        let (mut stream, _) = proxy_listener.accept().await.unwrap();
        assert!(
            read_http_request(&mut stream)
                .await
                .starts_with("CONNECT 127.0.0.1:9 ")
        );
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let mut socket = accept_codex_test_websocket(stream).await;
        receive_payload(&mut socket).await;
        assert!(assignment.possibly_sent());
        complete(&mut socket, RESPONSE).await;
        socket
    };
    let (response, mut socket) = timeout(WAIT, async {
        tokio::join!(client.create_response(&first, context()), other_end)
    })
    .await
    .unwrap();
    assert!(response.unwrap().connection_local_continuation);
    // 保留旧 tunnel，关闭接受新拨号的 listener，模拟只限制新拨号的冷却
    drop(proxy_listener);
    let key = CodexWebSocketPoolKey::new(base_url, ACCOUNT, CONVERSATION);
    assert_eq!(
        pool.scoped_egress_locator(&key)
            .continuation_owner(ACCOUNT, RESPONSE),
        Some((
            account_egress_key(&account, Some(member.proxy())),
            EgressContinuationState::Live
        ))
    );

    let next = continuation("member-lane");
    let next_assignment = EgressAssignment::member(&member);
    let client = backend
        .for_account_egress(&account, &next_assignment)
        .unwrap();
    let other_end = async {
        receive_payload(&mut socket).await;
        assert!(next_assignment.possibly_sent());
        complete(&mut socket, "resp_egress_member_reused").await;
    };
    let (response, ()) = timeout(WAIT, async {
        tokio::join!(client.create_response(&next, context()), other_end)
    })
    .await
    .unwrap();
    assert_eq!(
        response.unwrap().websocket_pool_decision.unwrap().kind(),
        "reuse"
    );
}

const PROVIDER_ACCOUNT: &str = "acct_provider_egress_continuation";
const PROVIDER_CLIENT_KEY: &str = "key_openai_initialized";

fn provider_turn(previous: Option<(&str, ProviderSessionState)>) -> Operation {
    let mut body = json!({"model": "gpt-5.4", "input": "hello", "store": false, "session_id": "egress-owner-session"});
    if let Some((response_id, _)) = &previous {
        body["previous_response_id"] = json!(response_id);
    }
    let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
        .unwrap()
        .with_context(Map::from_iter([
            (
                "downstream_websocket_connection_id".to_owned(),
                json!("egress-owner-lane"),
            ),
            ("use_websocket".to_owned(), json!(true)),
        ]));
    let mut generate = GenerateRequest::from_protocol_payload(payload);
    if let Some((_, state)) = previous {
        generate = generate.with_provider_session_state(state);
    }
    Operation::Generate(generate)
}

fn provider_continuation(request_id: &str, response_id: &str) -> AttemptContext {
    let key = ClientApiKeyId::new(PROVIDER_CLIENT_KEY).unwrap();
    let pin = NativeContinuationPin::new(
        PreviousResponseId::new(response_id),
        PreviousResponseId::new(response_id),
        key.clone(),
        ProviderKind::new("openai").unwrap(),
        ProviderAccountId::new(PROVIDER_ACCOUNT).unwrap(),
    );
    AttemptContext::new(
        RequestAttemptContext::new(ModelRequestId::new(request_id).unwrap(), key)
            .with_lease_metadata(crate::support::request_lease_metadata(
                request_id,
                PROVIDER_CLIENT_KEY,
            )),
        NonZeroU32::MIN,
        SystemTime::now() + WAIT,
        account_policy(),
        AccountAttemptContext::new(Default::default(), None, None)
            .with_account_scope(egress_account_scope(&[PROVIDER_ACCOUNT])),
        Some(ContinuationBinding::Pinned(pin)),
        CancellationToken::new(),
    )
    .with_continuation_attempt(ContinuationAttempt::Native)
}

async fn provider_session_update(
    mut stream: gateway_core::engine::provider::ProviderStream,
    expected_pool: WebSocketPoolKind,
) -> ProviderSessionState {
    let mut session = None;
    let mut pool = None;
    while let Some(event) = stream.next().await {
        let event = event.expect("successful continuation turn");
        if let Some(state) = event.session_update() {
            session = Some(state.clone());
        }
        if let Some(observation) = event.response_observation() {
            pool = observation.websocket_pool().or(pool);
        }
    }
    assert_eq!(pool, Some(expected_pool));
    let session = session.expect("provider continuation state");
    assert_eq!(session.payload()["continuation_scope"], "connection_local");
    session
}

#[tokio::test]
async fn provider_locates_the_live_owner_before_binding_its_egress_client() {
    use crate::admin::{
        initialized_attempt_context, initialized_provider_request, initialized_test_provider,
    };

    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let member = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: PROVIDER_ACCOUNT.to_owned(),
            name: PROVIDER_ACCOUNT.to_owned(),
            secret: secret("fixture-egress-owner"),
            verified_account: profile("workspace-egress-owner"),
            next_refresh_at: None,
            enabled: true,
        })
        .await;
    store.set_oauth_transport(PROVIDER_ACCOUNT, ResponsesTransport::PreferWebsocket);
    store.set_egress(
        PROVIDER_ACCOUNT,
        Some(proxy_at(primary.local_addr().unwrap())),
        None,
    );
    let account = set_egress_members(
        &store,
        PROVIDER_ACCOUNT,
        [EgressMember::new(1, proxy_at(member.local_addr().unwrap()))],
    )
    .await;
    let hold = initialized_attempt_context("req_hold_owner_primary", PROVIDER_ACCOUNT);
    let primary_in_flight = reserve_egress(&account, &hold).unwrap();
    assert_eq!(primary_in_flight.position(), 0);

    let origin_address = origin.local_addr().unwrap();
    let provider =
        initialized_test_provider(store.clone(), format!("http://{origin_address}")).await;
    let first = provider
        .clone()
        .execute(
            initialized_provider_request(provider_turn(None), PROVIDER_ACCOUNT),
            initialized_attempt_context("req_egress_owner_seed", PROVIDER_ACCOUNT),
        )
        .await
        .unwrap();
    let upstream = async {
        let (mut tcp, _) = member.accept().await.unwrap();
        assert!(
            read_http_request(&mut tcp)
                .await
                .starts_with(&format!("CONNECT {origin_address} "))
        );
        tcp.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let mut socket = accept_codex_test_websocket(tcp).await;
        receive_payload(&mut socket).await;
        complete(&mut socket, RESPONSE).await;
        socket
    };
    let (first_state, mut socket) = timeout(WAIT, async {
        tokio::join!(
            provider_session_update(first, WebSocketPoolKind::New),
            upstream
        )
    })
    .await
    .unwrap();

    // 另一条请求的拨号失败进入冷却，已建立的 owner socket 继续存活
    let failed_attempt = initialized_attempt_context("req_cool_owner_member", PROVIDER_ACCOUNT);
    let failed = reserve_egress(&account, &failed_attempt).unwrap();
    assert_eq!(failed.position(), 1);
    EgressPlanner::shared().record_unreachable(
        &account,
        Some(failed_attempt.request_id()),
        EgressUse::Lease(&failed),
    );
    drop(failed);
    let fresh = initialized_attempt_context("req_fresh_during_owner_cooldown", PROVIDER_ACCOUNT);
    assert_eq!(reserve_egress(&account, &fresh).unwrap().position(), 0);

    let next = provider
        .clone()
        .execute(
            initialized_provider_request(
                provider_turn(Some((RESPONSE, first_state))),
                PROVIDER_ACCOUNT,
            ),
            provider_continuation("req_resume_cooled_owner", RESPONSE),
        )
        .await
        .unwrap();
    const NEXT_RESPONSE: &str = "resp_egress_owner_resumed";
    let upstream = async {
        let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&frame).unwrap()["previous_response_id"],
            RESPONSE
        );
        complete(&mut socket, NEXT_RESPONSE).await;
    };
    let (next_state, ()) = timeout(WAIT, async {
        tokio::join!(
            provider_session_update(next, WebSocketPoolKind::Reuse),
            upstream
        )
    })
    .await
    .unwrap();
    assert_no_dial(&member).await;
    // 复用已定位的续接连接不构成拨号恢复证据，成员冷却保持
    let after = initialized_attempt_context("req_fresh_after_owner_success", PROVIDER_ACCOUNT);
    assert_eq!(reserve_egress(&account, &after).unwrap().position(), 0);

    set_egress_members(&store, PROVIDER_ACCOUNT, []).await;
    let mut removed = provider
        .execute(
            initialized_provider_request(
                provider_turn(Some((NEXT_RESPONSE, next_state))),
                PROVIDER_ACCOUNT,
            ),
            provider_continuation("req_resume_removed_owner", NEXT_RESPONSE),
        )
        .await
        .unwrap();
    let error = timeout(WAIT, async {
        loop {
            match removed.next().await {
                Some(Err(error)) => break error,
                Some(Ok(event)) => assert!(!event.has_client_event()),
                None => panic!("removed egress must refuse continuation"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ContinuationRecoveryRequired
    );
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(
        error.continuation_unavailable_reason(),
        Some("fresh_connection_required")
    );
    assert_no_dial(&member).await;
    assert_no_dial(&primary).await;
    assert_no_dial(&origin).await;
    drop(primary_in_flight);
}

#[tokio::test]
async fn responses_http_egress_preserves_fixed_request_bytes() {
    for grouped in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let backend = backend(&format!("http://{address}"));
        let baseline = account().with_outbound_proxy(grouped.then(|| proxy_at(address)));
        let (account, assignment) = if grouped {
            let member = EgressMember::new(1, proxy_at(address));
            let assignment = EgressAssignment::member(&member);
            let account = baseline
                .clone()
                .with_outbound_proxy(Some(OutboundProxy::parse("http://127.0.0.1:9").unwrap()))
                .with_egress(EgressGroup {
                    declared: true,
                    members: Arc::from([member]),
                });
            (account, assignment)
        } else {
            (baseline.clone(), EgressAssignment::primary(&baseline))
        };
        let previous = backend.for_account(&baseline).unwrap();
        let assigned = backend.for_account_egress(&account, &assignment).unwrap();
        let mut request = request("http-wire");
        request.force_http_sse = true;
        let mut requests = Vec::new();
        for client in [previous, assigned] {
            let other_end = async {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let request = read_http_request_with_body(&mut tcp).await;
                let body = format!("data: {}\n\n", completed_websocket_response(RESPONSE, 2, 1));
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                tcp.write_all(headers.as_bytes()).await.unwrap();
                tcp.write_all(body.as_bytes()).await.unwrap();
                request
            };
            let (response, request_bytes) = timeout(WAIT, async {
                tokio::join!(client.create_response(&request, context()), other_end)
            })
            .await
            .unwrap();
            assert_eq!(response.unwrap().transport, CodexBackendTransport::HttpSse);
            requests.push(request_bytes);
        }
        assert_eq!(requests[0], requests[1]);
        assert!(assignment.possibly_sent());
    }
}

#[tokio::test]
async fn websocket_upload_stays_marked_when_the_http_fallback_cannot_connect() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = backend(&format!("http://{}", listener.local_addr().unwrap()));
    let assignment = EgressAssignment::primary(&account());
    let client = backend.for_account_egress(&account(), &assignment).unwrap();
    let request = pooled_websocket_request(CONVERSATION);
    let other_end = async {
        let (tcp, _) = listener.accept().await.unwrap();
        drop(listener);
        let mut socket = accept_codex_test_websocket(tcp).await;
        receive_payload(&mut socket).await;
        assert!(
            assignment.possibly_sent(),
            "WS upload precedes HTTP fallback"
        );
        socket
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Size,
                reason: "fixture close".into(),
            })))
            .await
            .unwrap();
        socket
    };
    let (result, _socket) = timeout(WAIT, async {
        tokio::join!(client.create_response(&request, context()), other_end)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(CodexClientError::Http(error)) if error.is_connect()));
    assert!(assignment.possibly_sent());
}

#[tokio::test]
async fn responses_http_marks_handoff_even_when_a_member_refuses_tcp() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let proxy = OutboundProxy::parse(&format!("http://{}", socket.local_addr().unwrap())).unwrap();
    let member = EgressMember::new(1, proxy);
    let account = account()
        .with_outbound_proxy(Some(OutboundProxy::parse("http://127.0.0.1:9").unwrap()))
        .with_egress(EgressGroup {
            declared: true,
            members: Arc::from([member.clone()]),
        });
    let backend = backend("http://127.0.0.1:9");
    let assignment = EgressAssignment::member(&member);
    let client = backend.for_account_egress(&account, &assignment).unwrap();
    let mut request = request("http-refused");
    request.force_http_sse = true;
    assert!(!assignment.possibly_sent());
    let result = timeout(WAIT, client.create_response(&request, context()))
        .await
        .unwrap();
    assert!(matches!(result, Err(CodexClientError::Http(error)) if error.is_connect()));
    assert!(assignment.possibly_sent());
}

#[tokio::test]
async fn blocked_plugin_upstream_proxy_prevents_http_and_websocket_connections() {
    use gateway_host::outbound::{HttpClient, HttpErrorKind, HttpRequest, NetworkPolicy};
    use provider_openai::credential::egress::dial_proxy;

    let blocked = account().with_egress(EgressGroup {
        declared: true,
        members: Arc::from([EgressMember::new(
            1,
            OutboundProxy::parse("http://127.0.0.1:9").unwrap(),
        )]),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = HttpClient::new().unwrap();
    let network = NetworkPolicy::new(&["127.0.0.1/32".to_owned()]).unwrap();
    let request = || HttpRequest {
        method: "GET".to_owned(),
        url: url.clone(),
        headers: Vec::new(),
        body: Vec::new(),
        maximum_body_bytes: 0,
    };
    // 适配器返回 dial_proxy 投影，HTTP 与 WS 回调均交给宿主受管 client
    let proxy = dial_proxy(&blocked);
    let http = client.open(request(), proxy, &network, WAIT).await;
    let ws = client
        .open_websocket(request(), proxy, &network, WAIT)
        .await;
    for error in [
        http.err().expect("blocked HTTP"),
        ws.err().expect("blocked WS"),
    ] {
        assert_eq!(error.kind(), HttpErrorKind::InvalidRequest);
        assert_eq!(error.reason(), "proxy");
        assert_eq!(error.send_state, UpstreamSendState::NotSent);
    }
    assert!(
        timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}
