//! The catalogue for apps to keep offline (public: the facts product pages
//! show, no stock), see docs/api/24-offline-catalogue.md:
//!
//! - `GET /catalogue/offline/version?lang=`: `{version, count}`; fetch the
//!   pages again only when the version changed
//! - `GET /catalogue/offline?lang=&after=&limit=`: `{items, next}`, pages of up
//!   to 2000 rows; pass `next` as `after` until it is null

use axum::{
    extract::{Query, State},
    http::header,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use rcommerce_core::common::locale::normalize_locale;
use rcommerce_core::services::offline_catalogue::{self, MAX_PAGE};
use rcommerce_core::Error;
use serde::Deserialize;

use crate::state::AppState;

/// Answers may be kept a minute by browsers and proxies
const CACHE: (header::HeaderName, &str) = (header::CACHE_CONTROL, "public, max-age=60");

#[derive(Debug, Default, Deserialize)]
pub struct VersionQuery {
    pub lang: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    pub lang: Option<String>,
    pub after: Option<String>,
    pub limit: Option<i64>,
}

/// The language asked for, or the store's
fn locale(state: &AppState, lang: Option<&str>) -> String {
    lang.and_then(normalize_locale)
        .unwrap_or_else(|| state.email_locale.clone())
}

/// `GET /catalogue/offline/version`
async fn version(
    State(state): State<AppState>,
    Query(query): Query<VersionQuery>,
) -> Result<impl IntoResponse, Error> {
    let locale = locale(&state, query.lang.as_deref());
    let version = state
        .offline_versions
        .version(state.db.pool(), &locale)
        .await?;
    Ok(([CACHE], Json(version)))
}

/// `GET /catalogue/offline`
async fn page(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> Result<impl IntoResponse, Error> {
    let locale = locale(&state, query.lang.as_deref());
    let limit = query.limit.unwrap_or(MAX_PAGE);
    let page =
        offline_catalogue::page(state.db.pool(), &locale, query.after.as_deref(), limit).await?;
    Ok(([CACHE], Json(page)))
}

/// Public routes
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/catalogue/offline/version", get(version))
        .route("/catalogue/offline", get(page))
}
