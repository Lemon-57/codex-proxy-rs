//! Cloud Code 上游 HTTP、响应解包与错误事实

mod api_key;
mod client;
pub(crate) mod compat;
mod count;
mod failure;
mod headers;
pub(crate) mod health;
mod json;
mod pool;
mod request;
pub(crate) mod response;
mod signatures;
mod tool_ids;
pub(crate) use api_key::GenAiClient;
pub(crate) use client::{Catalog, CloudCodeClient, GenerateMode, Model, unwrap_frame};
pub(crate) use compat::{GenerateRequestOptions, WireCompatOptions, should_force_upstream_sse};
pub(crate) use count::count_events;
pub(crate) use failure::{
    AccountRejection, account_rejection, client_error, connection_test_error, is_bare_generic_429,
    is_local_guard_refusal, is_placeholder_only_eof, is_request_rejection, local_guard_429, sent,
    unsent,
};
pub(crate) use headers::request_headers;
pub(crate) use pool::ClientPool;
pub(crate) use request::upstream_session_id;
pub(crate) use response::{ResponseContext, events, events_from_upstream, genai_events};
pub(crate) mod account;
