//! Shop staff stock tools (`inventory` permission), see
//! docs/api/06-inventory-api.md:
//!
//! - `GET /admin/inventory/lookup?code=`: the product or variant a scanned
//!   GTIN or SKU names, with its stock in every location
//! - `GET|POST /admin/inventory/transfers`, `GET /admin/inventory/transfers/:id`,
//!   `POST /admin/inventory/transfers/:id/ship|receive|cancel`: stock moved
//!   between locations
//! - `GET|POST /admin/inventory/counts`, `GET /admin/inventory/counts/:id`,
//!   `POST /admin/inventory/counts/:id/lines|apply|cancel`: stock counts

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Extension, Json, Router,
};
use rcommerce_core::inventory::counts::{CountFilter, CountLineInput, Counts, NewCount};
use rcommerce_core::inventory::lookup;
use rcommerce_core::inventory::transfers::{NewTransfer, ReceiveInput, TransferFilter, Transfers};
use rcommerce_core::services::{Action, Resource};
use rcommerce_core::Error;
use serde::Deserialize;
use tracing::info;
use uuid::Uuid;

use crate::middleware::JwtAuth;
use crate::state::AppState;

type ApiResult<T> = Result<T, Error>;

/// Inventory access: global admins, or callers holding the inventory scope
fn require(auth: &JwtAuth, action: Action) -> ApiResult<()> {
    if auth.is_admin() || auth.can(Resource::Inventory, action) {
        Ok(())
    } else {
        Err(Error::forbidden("Inventory access required"))
    }
}

fn transfers(state: &AppState) -> Transfers {
    Transfers::new(state.db.pool().clone())
}

fn counts(state: &AppState) -> Counts {
    Counts::new(state.db.pool().clone())
}

#[derive(Debug, Deserialize)]
pub struct LookupQuery {
    pub code: String,
}

/// `GET /admin/inventory/lookup?code=`
async fn find_code(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Query(query): Query<LookupQuery>,
) -> ApiResult<Json<lookup::StockLookup>> {
    require(&auth, Action::Read)?;
    if query.code.len() > 64 {
        return Err(Error::validation("code: at most 64 characters"));
    }
    lookup::find(state.db.pool(), &query.code)
        .await?
        .map(Json)
        .ok_or_else(|| Error::not_found("No product has this code"))
}

/// `GET /admin/inventory/transfers?location_id=&direction=in|out&status=`
async fn list_transfers(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Query(filter): Query<TransferFilter>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Read)?;
    let (list, total) = transfers(&state).list(&filter).await?;
    Ok(Json(
        serde_json::json!({ "transfers": list, "total": total }),
    ))
}

/// `POST /admin/inventory/transfers`
async fn create_transfer(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Json(body): Json<NewTransfer>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    require(&auth, Action::Write)?;
    let transfer = transfers(&state).create(&body, auth.customer_id).await?;
    info!(target: "audit", actor = %auth.customer_id, transfer = %transfer.number, "stock transfer prepared");
    Ok((StatusCode::CREATED, Json(serde_json::to_value(transfer)?)))
}

/// `GET /admin/inventory/transfers/:id`
async fn get_transfer(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Read)?;
    let transfer = transfers(&state)
        .get(id)
        .await?
        .ok_or_else(|| Error::not_found("Transfer not found"))?;
    Ok(Json(serde_json::to_value(transfer)?))
}

/// `POST /admin/inventory/transfers/:id/ship`
async fn ship_transfer(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Write)?;
    let transfer = transfers(&state).ship(id, auth.customer_id).await?;
    info!(target: "audit", actor = %auth.customer_id, transfer = %transfer.number, "stock transfer shipped");
    Ok(Json(serde_json::to_value(transfer)?))
}

/// `POST /admin/inventory/transfers/:id/receive` `{"lines": [{line_id, received}]}`
/// (`{}` when everything arrived). The body is required: one that does not
/// parse is refused, never taken as "everything arrived".
async fn receive_transfer(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
    Json(input): Json<ReceiveInput>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Write)?;
    let transfer = transfers(&state)
        .receive(id, &input, auth.customer_id)
        .await?;
    info!(target: "audit", actor = %auth.customer_id, transfer = %transfer.number, "stock transfer received");
    Ok(Json(serde_json::to_value(transfer)?))
}

/// `POST /admin/inventory/transfers/:id/cancel`
async fn cancel_transfer(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Write)?;
    let transfer = transfers(&state).cancel(id).await?;
    info!(target: "audit", actor = %auth.customer_id, transfer = %transfer.number, "stock transfer cancelled");
    Ok(Json(serde_json::to_value(transfer)?))
}

/// `GET /admin/inventory/counts?location_id=&status=`
async fn list_counts(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Query(filter): Query<CountFilter>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Read)?;
    let list = counts(&state).list(&filter).await?;
    Ok(Json(serde_json::json!({ "counts": list })))
}

/// `POST /admin/inventory/counts`
async fn create_count(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Json(body): Json<NewCount>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    require(&auth, Action::Write)?;
    let count = counts(&state).create(&body, auth.customer_id).await?;
    info!(target: "audit", actor = %auth.customer_id, count = %count.id, "stock count started");
    Ok((StatusCode::CREATED, Json(serde_json::to_value(count)?)))
}

/// `GET /admin/inventory/counts/:id`
async fn get_count(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Read)?;
    let count = counts(&state)
        .get(id)
        .await?
        .ok_or_else(|| Error::not_found("Count not found"))?;
    Ok(Json(serde_json::to_value(count)?))
}

/// `POST /admin/inventory/counts/:id/lines` `{product_id, variant_id, quantity, mode: add|set}`
async fn count_line(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
    Json(body): Json<CountLineInput>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Write)?;
    let line = counts(&state)
        .count_line(id, &body, auth.customer_id)
        .await?;
    Ok(Json(serde_json::to_value(line)?))
}

/// `POST /admin/inventory/counts/:id/apply`
async fn apply_count(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Write)?;
    let count = counts(&state).apply(id, auth.customer_id).await?;
    info!(target: "audit", actor = %auth.customer_id, count = %id, lines = count.lines.len(), "stock count applied");
    Ok(Json(serde_json::to_value(count)?))
}

/// `POST /admin/inventory/counts/:id/cancel`
async fn cancel_count(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require(&auth, Action::Write)?;
    let count = counts(&state).cancel(id, auth.customer_id).await?;
    info!(target: "audit", actor = %auth.customer_id, count = %id, "stock count cancelled");
    Ok(Json(serde_json::to_value(count)?))
}

/// Staff routes; the caller mounts them behind the admin middleware
pub fn admin_router() -> Router<AppState> {
    Router::new()
        .route("/admin/inventory/lookup", get(find_code))
        .route(
            "/admin/inventory/transfers",
            get(list_transfers).post(create_transfer),
        )
        .route("/admin/inventory/transfers/{id}", get(get_transfer))
        .route("/admin/inventory/transfers/{id}/ship", post(ship_transfer))
        .route(
            "/admin/inventory/transfers/{id}/receive",
            post(receive_transfer),
        )
        .route(
            "/admin/inventory/transfers/{id}/cancel",
            post(cancel_transfer),
        )
        .route(
            "/admin/inventory/counts",
            get(list_counts).post(create_count),
        )
        .route("/admin/inventory/counts/{id}", get(get_count))
        .route("/admin/inventory/counts/{id}/lines", post(count_line))
        .route("/admin/inventory/counts/{id}/apply", post(apply_count))
        .route("/admin/inventory/counts/{id}/cancel", post(cancel_count))
}
