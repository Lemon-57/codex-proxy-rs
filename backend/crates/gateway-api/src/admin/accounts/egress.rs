//! 附加出口管理路由、请求限制与业务错误响应

use axum::{
    Json,
    extract::{DefaultBodyLimit, rejection::JsonRejection},
};
use gateway_admin::{
    model::{AdminErrorKind, auth::AdminPrincipal},
    ports::store::{EgressAccountsQuery, EgressCommitInput, EgressRejection, UpdateEgressSettings},
};

use crate::SessionState;

use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptQuery {
    idempotency_key: String,
}

pub(super) fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/admin/accounts/egress/accounts", get(list::<S>))
        .route(
            "/api/admin/accounts/egress/commit",
            get(receipt::<S>).post(commit::<S>),
        )
        .route(
            "/api/admin/accounts/egress/settings",
            get(settings::<S>).post(update_settings::<S>),
        )
        .layer(DefaultBodyLimit::max(64 * 1024))
}

async fn list<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    query: Result<AdminQuery<EgressAccountsQuery>, AdminError>,
) -> Result<impl IntoResponse, AdminError> {
    let AdminQuery(query) = query.map_err(|_| invalid_request(EgressRejection::InvalidRequest))?;
    let page = state
        .admin_services()
        .accounts()
        .egress_accounts(query)
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(StatusCode::OK, AdminEnvelope::ok(page)))
}

async fn commit<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    input: Result<Json<EgressCommitInput>, JsonRejection>,
) -> Result<impl IntoResponse, AdminError> {
    reject_plugin(&auth)?;
    let Json(input) = input.map_err(|_| invalid_request(EgressRejection::InvalidRequest))?;
    let receipt = state
        .admin_services()
        .accounts()
        .commit_egress(input, &auth.context().mutation_context())
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(receipt),
    ))
}

async fn receipt<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    query: Result<AdminQuery<ReceiptQuery>, AdminError>,
) -> Result<impl IntoResponse, AdminError> {
    let AdminQuery(query) = query.map_err(|_| invalid_request(EgressRejection::InvalidRequest))?;
    let receipt = state
        .admin_services()
        .accounts()
        .egress_receipt(&query.idempotency_key)
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(receipt),
    ))
}

async fn settings<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError> {
    let settings = state
        .admin_services()
        .accounts()
        .egress_settings()
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(settings),
    ))
}

async fn update_settings<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    input: Result<Json<UpdateEgressSettings>, JsonRejection>,
) -> Result<impl IntoResponse, AdminError> {
    reject_plugin(&auth)?;
    let Json(input) = input.map_err(|_| invalid_request(EgressRejection::InvalidRequest))?;
    let settings = state
        .admin_services()
        .accounts()
        .update_egress_settings(input, &auth.context().mutation_context())
        .await
        .map_err(map_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(settings),
    ))
}

fn invalid_request(rejection: EgressRejection) -> AdminError {
    AdminError::invalid_request(StatusCode::UNPROCESSABLE_ENTITY, rejection.code())
}

fn reject_plugin(auth: &AdminAuth) -> Result<(), AdminError> {
    if matches!(&auth.context().principal, AdminPrincipal::Plugin { .. }) {
        return Err(AdminError::forbidden());
    }
    Ok(())
}

fn map_error(error: AdminServiceError) -> AdminError {
    if error.kind() == AdminErrorKind::Invalid {
        let rejection = if error.message() == EgressRejection::UrlNotCanonical.code() {
            EgressRejection::UrlNotCanonical
        } else {
            EgressRejection::InvalidRequest
        };
        return invalid_request(rejection).with_diagnostic(error);
    }
    map_service_error(error)
}
