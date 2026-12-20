// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
    Extension, Json, Router,
};
use rcommerce_core::repository::postgres::product_search::BEST_SELLING;
use rcommerce_core::services::promotion_service::{self, ProductOffers};
use serde::Deserialize;
use uuid::Uuid;

use crate::middleware::JwtAuth;
use crate::state::AppState;
use std::collections::HashMap;

use rcommerce_core::common::validation::validate_slug;
use rcommerce_core::models::{
    CreateProductRequest, Product, ProductCategory, UpdateProductRequest,
};
use rcommerce_core::repository::{
    normalize_locale, CatalogI18nRepository, CategoryRepository, CategoryTranslation,
    PostgresCategoryRepository, ProductTranslation,
};
use rcommerce_core::services::product_service::ProductList;
use rcommerce_core::services::{PaginationInfo, PaginationParams};
use rcommerce_core::{Error, Resource, SortDirection, SortParams};

/// The order a listing asks for (`None`: newest first)
fn listing_sort(sort: Option<&str>) -> Result<Option<SortParams>, Error> {
    let (field, direction) =
        match sort.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("newest") => return Ok(None),
            Some("price_asc") => ("price", SortDirection::Asc),
            Some("price_desc") => ("price", SortDirection::Desc),
            Some("name_asc") => ("title", SortDirection::Asc),
            Some("name_desc") => ("title", SortDirection::Desc),
            Some("best_selling") => (BEST_SELLING, SortDirection::Desc),
            Some(_) => return Err(Error::validation(
                "sort must be newest, best_selling, price_asc, price_desc, name_asc or name_desc",
            )),
        };
    Ok(Some(SortParams {
        field: field.to_string(),
        direction,
    }))
}

/// `?lang=` on storefront routes. The language is part of the URL (not
/// Accept-Language) so CDN and browser caches key on it without `Vary`.
#[derive(Debug, Deserialize, Default)]
pub struct LangParams {
    lang: Option<String>,
}

/// The translation locale for `?lang=` ("fr-BE" -> "fr"); None = base text
fn requested_locale(lang: Option<&str>) -> Option<String> {
    lang.and_then(normalize_locale)
}

/// List products, optionally in one category (`?category=`, base or translated
/// slug) and/or matching a full-text search (`?q=`, best match first), with
/// text in `?lang=` where translated
pub async fn list_products(
    State(state): State<AppState>,
    Query(params): Query<ListProductsParams>,
    // Set by optional_auth_middleware; absent (anonymous) when a router mounts
    // this route without it. Admins keep exact counts in the listing, like
    // the detail view; everyone else gets the in-stock flag only.
    auth: Option<Extension<Option<JwtAuth>>>,
) -> Result<Json<serde_json::Value>, Error> {
    let is_admin = cost_price_visible(auth.and_then(|Extension(auth)| auth).as_ref());
    let sort = listing_sort(params.sort.as_deref())?;
    check_price_range(&params)?;
    let locale = requested_locale(params.lang.as_deref());
    let i18n = CatalogI18nRepository::new(state.db.pool().clone());
    let category_filter = if let Some(category_slug) = params.category.as_deref() {
        match i18n
            .category_id_by_slug(category_slug, locale.as_deref())
            .await
        {
            Ok(Some(id)) => Some(id),
            Ok(None) => return Ok(Json(empty_product_list())),
            Err(e) => {
                tracing::error!("Failed to lookup category {}: {}", category_slug, e);
                return Ok(Json(empty_product_list()));
            }
        }
    } else {
        None
    };

    let page = product_page(
        &state,
        &i18n,
        &params,
        locale.as_deref(),
        category_filter,
        sort,
    );
    let product_list = match page.await {
        Ok(list) => list,
        Err(e) => {
            tracing::error!("Failed to list products: {}", e);
            return Ok(Json(empty_product_list()));
        }
    };

    let cards =
        ProductCards::load(&state, &product_list.products, locale.as_deref(), is_admin).await;
    let products = cards.into_cards(product_list.products);
    Ok(Json(product_list_json(products, &product_list.pagination)))
}

/// A price range whose bounds are the wrong way round is refused
fn check_price_range(params: &ListProductsParams) -> Result<(), Error> {
    match (params.min_price, params.max_price) {
        (Some(min), Some(max)) if min > max => {
            Err(Error::validation("min_price is above max_price"))
        }
        _ => Ok(()),
    }
}

/// The requested page: with `?q=` alone, search hits in relevance order (in the
/// requested language); otherwise the active products matching the category, the
/// search words (base text and SKUs), the price range, in the requested order
async fn product_page(
    state: &AppState,
    i18n: &CatalogI18nRepository,
    params: &ListProductsParams,
    locale: Option<&str>,
    category_id: Option<Uuid>,
    sort: Option<SortParams>,
) -> rcommerce_core::Result<ProductList> {
    let pagination = PaginationParams {
        page: params.page.filter(|p| *p >= 1).unwrap_or(1),
        per_page: params.per_page.unwrap_or(20).clamp(1, 100),
    };
    let query = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let on_sale = params.on_sale == Some(true);
    let plain_search = sort.is_none()
        && params.min_price.is_none()
        && params.max_price.is_none()
        && params.featured != Some(true)
        && !on_sale;
    match query {
        Some(query) if plain_search => {
            search_page(state, i18n, query, locale, category_id, &pagination).await
        }
        _ => {
            let product_ids = if on_sale {
                let promotions = state.retail_promotions.get().await?;
                let mut conn = state.db.pool().acquire().await?;
                promotion_service::on_sale_products(&mut conn, &promotions).await?
            } else {
                None
            };
            let filter = rcommerce_core::models::ProductFilter {
                status: Some(rcommerce_core::models::ProductStatus::Active),
                category_id,
                query: query.map(str::to_string),
                price_min: params.min_price,
                price_max: params.max_price,
                featured: params.featured,
                product_ids,
                ..Default::default()
            };
            state
                .product_service
                .list_products_sorted(Some(filter), pagination, sort)
                .await
        }
    }
}

/// Response of a product listing
fn product_list_json(
    products: Vec<serde_json::Value>,
    pagination: &PaginationInfo,
) -> serde_json::Value {
    serde_json::json!({
        "products": products,
        "meta": {
            "total": pagination.total,
            "page": pagination.page,
            "per_page": pagination.per_page,
            "total_pages": pagination.total_pages
        }
    })
}

/// Response of a listing that matches nothing (or failed)
fn empty_product_list() -> serde_json::Value {
    let pagination = PaginationInfo {
        page: 1,
        per_page: 20,
        total: 0,
        total_pages: 0,
    };
    product_list_json(Vec::new(), &pagination)
}

/// Card data for one page of products. First images, categories, review
/// aggregates and bundle purchasability are one query each for the whole
/// page, run concurrently (the images and categories used to cost two
/// queries per product), as are the translations in the requested language
/// and the retail promotions. A failing lookup leaves its fields empty.
struct ProductCards {
    images: HashMap<Uuid, String>,
    categories: HashMap<Uuid, Vec<serde_json::Value>>,
    reviews: HashMap<Uuid, (f64, i64)>,
    bundle_purchasable: HashMap<Uuid, bool>,
    /// Sellable units per (product, variant) from inventory_levels — the
    /// cart's source. Public cards expose only the in-stock flag, never a count.
    stock: HashMap<(Uuid, Option<Uuid>), i32>,
    /// Staff-only: exact counts in the listing (same rule as the detail view).
    is_admin: bool,
    /// Staff-only derived bundle counts (legacy counters, like admin detail).
    bundle_counts: HashMap<Uuid, i32>,
    translations: HashMap<Uuid, ProductTranslation>,
    offers: HashMap<Uuid, ProductOffers>,
}

/// The retail promotions of products (reduced price, prior price, offers);
/// signed-in trade customers get theirs from `/customers/me/prices`. The
/// promotions come from the store's short-lived copy (`retail_promotions`).
pub(crate) async fn retail_offers(
    state: &AppState,
    products: &[(Uuid, rust_decimal::Decimal)],
) -> rcommerce_core::Result<HashMap<Uuid, ProductOffers>> {
    if products.is_empty() {
        return Ok(HashMap::new());
    }
    let promotions = state.retail_promotions.get().await?;
    if promotions.is_empty() {
        return Ok(HashMap::new());
    }
    let mut conn = state.db.pool().acquire().await?;
    promotion_service::product_offers(&mut conn, &promotions, products).await
}

/// The products' translations in `locale` (none for the base text)
async fn card_translations(
    state: &AppState,
    ids: &[Uuid],
    locale: Option<&str>,
) -> rcommerce_core::Result<HashMap<Uuid, ProductTranslation>> {
    match locale {
        Some(locale) => {
            CatalogI18nRepository::new(state.db.pool().clone())
                .product_translations(ids, locale)
                .await
        }
        None => Ok(HashMap::new()),
    }
}

/// Stock of the bundles among the products, derived from their required
/// components; staff only (the public gets the in-stock flag)
async fn staff_bundle_counts(
    state: &AppState,
    products: &[Product],
    is_admin: bool,
) -> rcommerce_core::Result<HashMap<Uuid, i32>> {
    if !is_admin {
        return Ok(HashMap::new());
    }
    state
        .bundle_service
        .available_stock_many(&bundle_ids(products))
        .await
}

/// The bundles among the products
fn bundle_ids(products: &[Product]) -> Vec<Uuid> {
    products
        .iter()
        .filter(|p| matches!(p.product_type, rcommerce_core::models::ProductType::Bundle))
        .map(|p| p.id)
        .collect()
}

impl ProductCards {
    async fn load(
        state: &AppState,
        products: &[Product],
        locale: Option<&str>,
        is_admin: bool,
    ) -> Self {
        let ids: Vec<Uuid> = products.iter().map(|p| p.id).collect();
        let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
        let priced: Vec<(Uuid, rust_decimal::Decimal)> =
            products.iter().map(|p| (p.id, p.price)).collect();
        let (
            images,
            categories,
            reviews,
            bundle_purchasable,
            stock,
            bundle_counts,
            translations,
            offers,
        ) = tokio::join!(
            state.product_service.repository.find_first_images(&ids),
            cat_repo.categories_for_products(&ids, locale),
            review_aggregates(state, &ids),
            bundle_purchasable(state, products),
            state.inventory_service.available_stock_many(&ids),
            staff_bundle_counts(state, products, is_admin),
            card_translations(state, &ids, locale),
            retail_offers(state, &priced),
        );
        Self {
            images: or_empty(images, "product images"),
            categories: category_refs(or_empty(categories, "product categories")),
            reviews: or_empty(reviews, "review aggregates"),
            bundle_purchasable: or_empty(bundle_purchasable, "bundle purchasability"),
            stock: or_empty(stock, "availability"),
            is_admin,
            bundle_counts: or_empty(bundle_counts, "bundle stock"),
            translations: or_empty(translations, "product translations"),
            offers: or_empty(offers, "promotions"),
        }
    }

    /// The listing cards of a page of products, in order
    fn into_cards(mut self, products: Vec<Product>) -> Vec<serde_json::Value> {
        products.into_iter().map(|p| self.card(p)).collect()
    }

    /// The listing card of one product, translated when a translation was loaded
    fn card(&mut self, p: Product) -> serde_json::Value {
        let categories = self.categories.remove(&p.id).unwrap_or_default();
        let (average_rating, review_count) = self.reviews.get(&p.id).copied().unwrap_or((0.0, 0));
        let t = self.translations.remove(&p.id);
        let in_stock =
            product_in_stock(p.id, p.product_type, &self.bundle_purchasable, &self.stock);
        let mut card = serde_json::json!({
            "id": p.id,
            "title": t.as_ref().map_or(&p.title, |t| &t.title),
            "slug": t.as_ref().map_or(&p.slug, |t| &t.slug),
            "sku": p.sku,
            "price": p.price,
            "currency": p.currency,
            "description": t.as_ref().map_or(p.description.as_ref(), |t| t.description.as_ref()),
            "seo_description": t.as_ref().map_or(p.seo_description.as_ref(), |t| t.seo_description.as_ref()),
            "locale": t.as_ref().map(|t| &t.locale),
            "is_active": p.is_active,
            "product_type": format!("{:?}", p.product_type).to_lowercase(),
            "in_stock": in_stock,
            "image": self.images.get(&p.id),
            "categories": categories,
            "average_rating": average_rating,
            "review_count": review_count,
            "promotion": self.offers.remove(&p.id),
            "created_at": p.created_at
        });
        if self.is_admin {
            // Staff keep exact counts (same rule as cost_price / admin detail):
            // bundles show the derived count, everything else the stored one.
            let count = if matches!(p.product_type, rcommerce_core::models::ProductType::Bundle) {
                self.bundle_counts
                    .get(&p.id)
                    .copied()
                    .unwrap_or(p.inventory_quantity)
            } else {
                p.inventory_quantity
            };
            card["inventory_quantity"] = serde_json::json!(count);
        }
        card
    }
}

/// The public in-stock flag, from the cart's own source so it can never
/// disagree with what the cart will allow: bundles follow their components'
/// inventory_levels (the atomic cart gate), everything else the product's
/// and variants' levels. Exact counts are internal and never serialized
/// for the public.
fn product_in_stock(
    id: Uuid,
    product_type: rcommerce_core::models::ProductType,
    bundle_purchasable: &HashMap<Uuid, bool>,
    stock: &HashMap<(Uuid, Option<Uuid>), i32>,
) -> bool {
    match product_type {
        rcommerce_core::models::ProductType::Bundle => {
            bundle_purchasable.get(&id).copied().unwrap_or(false)
        }
        // A variable product is purchasable when any VARIANT has stock — the
        // cart gates each selected variant's own rows.
        rcommerce_core::models::ProductType::Variable => {
            stock
                .iter()
                .filter(|((pid, vid), _)| *pid == id && vid.is_some())
                .map(|(_, n)| i64::from(*n))
                .sum::<i64>()
                > 0
        }
        // Everything else is added with no variant: the cart gates the
        // no-variant rows only, so stray variant rows must not flip the flag.
        _ => stock.get(&(id, None)).copied().unwrap_or(0) > 0,
    }
}

/// Cart-truthful purchasability of the bundles among the products:
/// component inventory_levels, the same gate the atomic cart mutation applies.
async fn bundle_purchasable(
    state: &AppState,
    products: &[Product],
) -> rcommerce_core::Result<HashMap<Uuid, bool>> {
    state
        .bundle_service
        .purchasable_many(&bundle_ids(products))
        .await
}

/// Each product's categories as `{id, name, slug}` references
fn category_refs(
    categories: HashMap<Uuid, Vec<ProductCategory>>,
) -> HashMap<Uuid, Vec<serde_json::Value>> {
    categories
        .into_iter()
        .map(|(id, cats)| {
            let cats = cats
                .into_iter()
                .map(|c| serde_json::json!({"id": c.id, "name": c.name, "slug": c.slug}))
                .collect();
            (id, cats)
        })
        .collect()
}

/// Approved-review average and count per product, in one query
async fn review_aggregates(
    state: &AppState,
    product_ids: &[Uuid],
) -> Result<HashMap<Uuid, (f64, i64)>, sqlx::Error> {
    if product_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, Option<f64>, i64)>(
        r#"
        SELECT product_id, AVG(rating)::float8, COUNT(*)::int8
        FROM product_reviews
        WHERE product_id = ANY($1) AND status = 'approved'
        GROUP BY product_id
        "#,
    )
    .bind(product_ids)
    .fetch_all(state.db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|(product_id, avg, count)| (product_id, (avg.unwrap_or(0.0), count)))
        .collect())
}

/// The result of a card lookup, or nothing (logged) when it failed
fn or_empty<T: Default, E: std::fmt::Display>(result: Result<T, E>, what: &str) -> T {
    result.unwrap_or_else(|e| {
        tracing::error!("Failed to fetch {} for list: {}", what, e);
        T::default()
    })
}

/// One page of full-text search hits, in relevance order
async fn search_page(
    state: &AppState,
    i18n: &CatalogI18nRepository,
    query: &str,
    locale: Option<&str>,
    category_id: Option<Uuid>,
    pagination: &PaginationParams,
) -> rcommerce_core::Result<ProductList> {
    let offset = (pagination.page - 1) * pagination.per_page;
    let limit = pagination.per_page;
    let hits = match &state.catalog_search {
        Some(search) => match search
            .search(query, locale, category_id, limit, offset)
            .await
        {
            // No hit in Elasticsearch: PostgreSQL also matches SKUs and spellings
            // such as "25kg" for "25 kg"
            Ok(hits) if hits.total == 0 => {
                i18n.search_products(query, locale, category_id, limit, offset)
                    .await?
            }
            Ok(hits) => hits,
            Err(e) => {
                tracing::warn!("Elasticsearch search failed, using PostgreSQL: {}", e);
                i18n.search_products(query, locale, category_id, limit, offset)
                    .await?
            }
        },
        None => {
            i18n.search_products(query, locale, category_id, limit, offset)
                .await?
        }
    };
    let mut products = state
        .product_service
        .repository
        .find_by_ids(&hits.ids)
        .await?;
    let rank: HashMap<Uuid, usize> = hits
        .ids
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, i))
        .collect();
    products.sort_by_key(|p| rank.get(&p.id).copied().unwrap_or(usize::MAX));
    Ok(ProductList {
        products,
        pagination: PaginationInfo {
            page: pagination.page,
            per_page: pagination.per_page,
            total: hits.total,
            total_pages: (hits.total + pagination.per_page - 1) / pagination.per_page,
        },
    })
}

#[derive(Debug, Deserialize, Default)]
pub struct ListProductsParams {
    /// Category slug (base or translated)
    category: Option<String>,
    /// Search: a SKU first, then full text (every word as a title-word prefix or a
    /// whole word), then every word as a substring ignoring case, accents, spaces
    /// and decimal comma vs dot
    q: Option<String>,
    /// `newest` (default), `best_selling` (units sold over 90 days), `price_asc`,
    /// `price_desc`, `name_asc` or `name_desc`
    sort: Option<String>,
    /// `true`: only products staff marked as featured
    featured: Option<bool>,
    /// `true`: only products with a retail offer (reduced price or promotion)
    on_sale: Option<bool>,
    /// Lowest price, excluding tax
    min_price: Option<rust_decimal::Decimal>,
    /// Highest price, excluding tax
    max_price: Option<rust_decimal::Decimal>,
    /// 1-based page number (default 1)
    page: Option<i64>,
    /// Page size, clamped to 1..=100 (default 20)
    per_page: Option<i64>,
    /// Language of the returned text, e.g. "fr" (falls back to the base text)
    lang: Option<String>,
}

/// Whether a product can be shown publicly: inactive products are drafts,
/// visible to admins only
fn product_visible(is_active: bool, auth: Option<&JwtAuth>) -> bool {
    is_active || auth.is_some_and(|a| a.is_admin())
}

/// Get a product by ID or slug (base or translated; 404 when missing or a
/// draft). `?lang=` picks the text; `alternates` lists the slug in every
/// translated language (hreflang links).
pub async fn get_product(
    State(state): State<AppState>,
    // Set by optional_auth_middleware; absent (anonymous) when a router mounts
    // this route without it
    auth: Option<Extension<Option<JwtAuth>>>,
    Path(id): Path<String>,
    Query(params): Query<LangParams>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    let auth = auth.and_then(|Extension(auth)| auth);
    let locale = requested_locale(params.lang.as_deref());
    let i18n = CatalogI18nRepository::new(state.db.pool().clone());

    // The product row and its translations in one query (by UUID, else by slug)
    let not_found = || rcommerce_core::Error::not_found("Product not found");
    let found = i18n
        .product_with_translations(Uuid::parse_str(&id).ok(), &id, locale.as_deref())
        .await;
    let (p, translations) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return Err(not_found()),
        Err(e) => {
            tracing::error!("Failed to get product {}: {}", id, e);
            return Err(e);
        }
    };
    if !product_visible(p.is_active, auth.as_ref()) {
        return Err(not_found());
    }

    let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
    let product_ids = [p.id];
    let (related, categories, stock_map) = tokio::join!(
        state.product_service.load_related(p.id),
        cat_repo.categories_for_products(&product_ids, locale.as_deref()),
        state.inventory_service.available_stock_many(&product_ids),
    );
    let (variants, images, options) = related?;
    // Exact counts are internal (staff-only, like cost_price). The public
    // gets an in-stock flag from the cart's own source: inventory_levels
    // for products and variants, component levels for bundles. A failed
    // lookup fails safe to out-of-stock, never back to the legacy counter.
    let stock_map = stock_map.unwrap_or_else(|e| {
        tracing::error!("Failed to load availability for product {}: {}", p.id, e);
        HashMap::new()
    });
    let (inventory_quantity, in_stock) =
        if matches!(p.product_type, rcommerce_core::models::ProductType::Bundle) {
            // Staff still see today's derived count; the public flag follows
            // the cart's component-levels gate, not the legacy counters.
            let count = match state.bundle_service.available_stock(p.id).await {
                Ok(stock) => stock,
                Err(e) => {
                    tracing::error!("Failed to derive bundle stock for product {}: {}", p.id, e);
                    p.inventory_quantity
                }
            };
            let purchasable = state
                .bundle_service
                .purchasable_many(&[p.id])
                .await
                .unwrap_or_else(|e| {
                    tracing::error!(
                        "Failed to load bundle availability for product {}: {}",
                        p.id,
                        e
                    );
                    HashMap::new()
                });
            (count, purchasable.get(&p.id).copied().unwrap_or(false))
        } else {
            (
                p.inventory_quantity,
                product_in_stock(p.id, p.product_type, &HashMap::new(), &stock_map),
            )
        };
    let categories: Vec<serde_json::Value> = categories
        .unwrap_or_default()
        .remove(&p.id)
        .unwrap_or_default()
        .into_iter()
        .map(|c| serde_json::json!({"id": c.id, "name": c.name, "slug": c.slug}))
        .collect();
    let t = locale
        .as_deref()
        .and_then(|locale| translations.iter().find(|t| t.locale == locale));
    let alternates: Vec<serde_json::Value> = translations
        .iter()
        .map(|t| serde_json::json!({"locale": t.locale, "slug": t.slug}))
        .collect();

    let is_admin = cost_price_visible(auth.as_ref());
    let mut product = serde_json::json!({
        "id": p.id,
        "title": t.map_or(&p.title, |t| &t.title),
        "slug": t.map_or(&p.slug, |t| &t.slug),
        "description": t.map_or(p.description.as_ref(), |t| t.description.as_ref()),
        "locale": t.map(|t| &t.locale),
        "alternates": alternates,
        "sku": p.sku,
        "gtin": p.gtin,
        "price": p.price,
        "compare_at_price": p.compare_at_price,
        "currency": p.currency,
        "pack_size": p.pack_size,
        "product_type": format!("{:?}", p.product_type).to_lowercase(),
        "in_stock": in_stock,
        "inventory_policy": p.inventory_policy,
        "inventory_management": p.inventory_management,
        "weight": p.weight,
        "weight_unit": p.weight_unit,
        "requires_shipping": p.requires_shipping,
        "is_active": p.is_active,
        "is_featured": p.is_featured,
        "seo_title": t.map_or(p.seo_title.as_ref(), |t| t.seo_title.as_ref()),
        "seo_description": t.map_or(p.seo_description.as_ref(), |t| t.seo_description.as_ref()),
        "created_at": p.created_at,
        "updated_at": p.updated_at,
        "published_at": p.published_at,
        "categories": categories,
        "variants": variants.into_iter().map(|v| {
            let mut j = serde_json::json!({
                "id": v.id,
                "title": v.title,
                "sku": v.sku,
                "gtin": v.gtin,
                "price": v.price,
                "pack_size": v.pack_size,
                "in_stock": stock_map.get(&(p.id, Some(v.id))).copied().unwrap_or(0) > 0
            });
            if is_admin {
                j["inventory_quantity"] = serde_json::json!(v.inventory_quantity);
            }
            j
        }).collect::<Vec<_>>(),
        "images": images.into_iter().map(|i| serde_json::json!({
            "id": i.id,
            "src": i.src,
            "alt_text": i.alt_text
        })).collect::<Vec<_>>(),
        "options": options.into_iter().map(|(opt, values)| serde_json::json!({
            "id": opt.id,
            "name": opt.name,
            "position": opt.position,
            "values": values.into_iter().map(|v| serde_json::json!({
                "id": v.id,
                "variant_id": v.variant_id,
                "value": v.value
            })).collect::<Vec<_>>()
        })).collect::<Vec<_>>()
    });
    // What the store pays for the product is staff-only: anonymous
    // visitors and customers never see it.
    if is_admin {
        product["cost_price"] = serde_json::json!(p.cost_price);
        product["inventory_quantity"] = serde_json::json!(inventory_quantity);
    }
    let offers = retail_offers(&state, &[(p.id, p.price)])
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("Failed to load the promotions of product {}: {}", p.id, e);
            HashMap::new()
        });
    product["promotion"] = serde_json::json!(offers.get(&p.id));
    Ok(Json(serde_json::json!({ "product": product })))
}

/// What the store pays for a product (`cost_price`) is staff-only:
/// anonymous visitors and customers never see it. Same shape as
/// [`product_visible`].
fn cost_price_visible(auth: Option<&JwtAuth>) -> bool {
    auth.is_some_and(|a| a.is_admin())
}

/// Derive a short purchase-option label from a pack product's title.
/// - contains "race pack" (case-insensitive) → "Race Pack"
/// - contains "party pack" or "大礼包" → "Party Pack"
/// - otherwise strip the base product's title prefix; fall back to "Pack"
fn pack_option_label(pack_title: &str, base_title: &str) -> String {
    let lower = pack_title.to_lowercase();
    if lower.contains("race pack") {
        return "Race Pack".to_string();
    }
    if lower.contains("party pack") || pack_title.contains("大礼包") {
        return "Party Pack".to_string();
    }
    let remainder = pack_title
        .trim_start_matches(base_title)
        .trim()
        .trim_start_matches(|c: char| c == '-' || c == '–' || c == '—' || c == ':')
        .trim();
    if remainder.is_empty() {
        "Pack".to_string()
    } else {
        remainder.to_string()
    }
}

/// List pack purchase options for a base product (public).
/// Returns one option per distinct active bundle product that has this
/// product as a bundle component, sorted by price ascending.
pub async fn get_pack_options(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    let detail = state
        .product_service
        .get_product(id)
        .await?
        .ok_or_else(|| rcommerce_core::Error::not_found("Product not found"))?;
    let base_title = detail.product.title;

    let mut packs = sqlx::query_as::<_, rcommerce_core::models::Product>(
        r#"
        SELECT DISTINCT ON (p.id) p.*
        FROM bundle_components bc
        JOIN products p ON p.id = bc.bundle_product_id
        WHERE bc.component_product_id = $1
          AND p.id <> $1
          AND p.is_active = true
        ORDER BY p.id, p.price ASC
        "#,
    )
    .bind(id)
    .fetch_all(state.db.pool())
    .await?;
    packs.sort_by(|a, b| a.price.cmp(&b.price));

    // Bundle packs: the flag follows the cart's component-levels gate
    let pack_ids: Vec<Uuid> = packs
        .iter()
        .filter(|p| matches!(p.product_type, rcommerce_core::models::ProductType::Bundle))
        .map(|p| p.id)
        .collect();
    let pack_purchasable: HashMap<Uuid, bool> = if pack_ids.is_empty() {
        HashMap::new()
    } else {
        state
            .bundle_service
            .purchasable_many(&pack_ids)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Failed to load pack availability: {}", e);
                HashMap::new()
            })
    };

    let pack_ids_all: Vec<Uuid> = packs.iter().map(|p| p.id).collect();
    let stock_map = state
        .inventory_service
        .available_stock_many(&pack_ids_all)
        .await
        .unwrap_or_else(|e| {
            tracing::error!("Failed to load pack availability: {}", e);
            HashMap::new()
        });
    let options: Vec<serde_json::Value> = packs
        .into_iter()
        .map(|p| {
            serde_json::json!({
                "product_id": p.id,
                "title": p.title,
                "slug": p.slug,
                "price": p.price,
                "currency": p.currency,
                "in_stock": product_in_stock(p.id, p.product_type, &pack_purchasable, &stock_map),
                "label": pack_option_label(&p.title, &base_title),
            })
        })
        .collect();

    Ok(Json(serde_json::json!({ "options": options })))
}

/// Create a new product (admins, and staff with `products:write`).
///
/// `inventory_quantity` is written to the default location's
/// `inventory_levels` row in the same transaction — the cart gate reads
/// levels, not the product column. Zero stock writes no row.
pub async fn create_product(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Json(request): Json<CreateProductRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), rcommerce_core::Error> {
    require_product_write(&auth)?;

    let product = state.product_service.create_product(request).await?;
    reindex_in_background(&state, vec![product.id]);

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": product.id,
            "title": product.title,
            "slug": product.slug,
            "price": product.price,
            "currency": product.currency,
            "is_active": product.is_active,
            "created_at": product.created_at,
        })),
    ))
}

/// Update a product (admins, and staff with `products:write`).
///
/// `inventory_quantity` is the ON-HAND count at the DEFAULT location: the
/// level row's available becomes on-hand minus the committed reservations
/// (derived from `stock_reservations`; a drifted reserved counter is healed
/// in the same write). Rows at other locations are managed by inventory
/// tools and are not touched here. Below the committed claim the available
/// goes negative — an honest oversold state the cart refuses.
pub async fn update_product(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateProductRequest>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    require_product_write(&auth)?;

    let product = state.product_service.update_product(id, request).await?;
    reindex_in_background(&state, vec![id]);

    Ok(Json(serde_json::json!({
        "id": product.id,
        "title": product.title,
        "slug": product.slug,
        "price": product.price,
        "currency": product.currency,
        "is_active": product.is_active,
        "updated_at": product.updated_at,
    })))
}

/// Delete a product (admins, and staff with `products:write`)
pub async fn delete_product(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, rcommerce_core::Error> {
    require_product_write(&auth)?;

    state.product_service.delete_product(id).await?;
    reindex_in_background(&state, vec![id]);

    Ok(StatusCode::NO_CONTENT)
}

/// Re-index products in the search engine after an admin change (no-op
/// without Elasticsearch). Runs in the background: a slow or unavailable search
/// engine must not fail the admin request.
fn reindex_in_background(state: &AppState, ids: Vec<Uuid>) {
    if let Some(search) = state.catalog_search.clone() {
        tokio::spawn(async move {
            if let Err(e) = search.index_products(&ids).await {
                tracing::error!("Search index update failed for {:?}: {}", ids, e);
            }
        });
    }
}

/// Product changes need write access to products: global admins have it, and
/// so does staff whose role grants `products:write`
fn require_product_write(auth: &JwtAuth) -> Result<(), rcommerce_core::Error> {
    if auth.can_write(Resource::Products) {
        Ok(())
    } else {
        Err(rcommerce_core::Error::forbidden("Admin access required"))
    }
}

/// Router for public product routes
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/products", get(list_products))
        .route("/products/{id}", get(get_product))
        .route("/products/{id}/pack-options", get(get_pack_options))
        .route("/categories", get(list_categories))
        .route("/categories/{slug}", get(get_category))
}

/// List all active product categories (`?lang=` for translated names and slugs),
/// in display order, each with its parent (`null` for a top category) and
/// `product_count`: its active products and those of the categories below it
pub async fn list_categories(
    State(state): State<AppState>,
    Query(params): Query<LangParams>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    let locale = requested_locale(params.lang.as_deref());
    let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
    let (categories, counts) = tokio::try_join!(cat_repo.list(1000, 0), cat_repo.product_counts())?;
    let mut translations = match locale.as_deref() {
        Some(locale) => {
            let ids: Vec<Uuid> = categories.iter().map(|c| c.id).collect();
            CatalogI18nRepository::new(state.db.pool().clone())
                .category_translations(&ids, locale)
                .await?
        }
        None => HashMap::new(),
    };
    Ok(Json(serde_json::json!({
        "categories": categories.into_iter().map(|c| {
            let t = translations.remove(&c.id);
            serde_json::json!({
                "id": c.id,
                "name": t.as_ref().map_or(&c.name, |t| &t.name),
                "slug": t.as_ref().map_or(&c.slug, |t| &t.slug),
                "description": t.as_ref().map_or(c.description.as_ref(), |t| t.description.as_ref()),
                "locale": t.as_ref().map(|t| &t.locale),
                "parent_id": c.parent_id,
                "sort_order": c.sort_order,
                "product_count": counts.get(&c.id).copied().unwrap_or(0),
            })
        }).collect::<Vec<_>>()
    })))
}

/// Get a single category by slug (base or translated) and include its products
pub async fn get_category(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(params): Query<LangParams>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    let locale = requested_locale(params.lang.as_deref());
    let i18n = CatalogI18nRepository::new(state.db.pool().clone());
    let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
    let not_found = || rcommerce_core::Error::not_found("Category not found");

    let category_id = i18n
        .category_id_by_slug(&slug, locale.as_deref())
        .await?
        .ok_or_else(not_found)?;
    let category = cat_repo
        .get_by_id(category_id)
        .await?
        .ok_or_else(not_found)?;
    let products = cat_repo.get_products(category.id, 100, 0).await?;

    let ids: Vec<Uuid> = products.iter().map(|p| p.id).collect();
    let category_ids = [category.id];
    let (mut category_t, product_t) = match locale.as_deref() {
        Some(locale) => tokio::try_join!(
            i18n.category_translations(&category_ids, locale),
            i18n.product_translations(&ids, locale),
        )?,
        None => (HashMap::new(), HashMap::new()),
    };
    let t = category_t.remove(&category.id);
    let products = category_products_json(products, product_t);

    Ok(Json(serde_json::json!({
        "category": {
            "id": category.id,
            "name": t.as_ref().map_or(&category.name, |t| &t.name),
            "slug": t.as_ref().map_or(&category.slug, |t| &t.slug),
            "description": t.as_ref().map_or(category.description.as_ref(), |t| t.description.as_ref()),
            "locale": t.as_ref().map(|t| &t.locale),
        },
        "products": products,
    })))
}

/// The products of a category page, translated where a translation was loaded
fn category_products_json(
    products: Vec<Product>,
    mut translations: HashMap<Uuid, ProductTranslation>,
) -> Vec<serde_json::Value> {
    products
        .into_iter()
        .map(|p| {
            let pt = translations.remove(&p.id);
            serde_json::json!({
                "id": p.id,
                "title": pt.as_ref().map_or(&p.title, |t| &t.title),
                "slug": pt.as_ref().map_or(&p.slug, |t| &t.slug),
                "price": p.price,
                "currency": p.currency,
                "is_active": p.is_active,
            })
        })
        .collect()
}

/// Body of PUT .../translations/:locale (product or category)
#[derive(Debug, Deserialize)]
pub struct TranslationInput {
    /// Product title or category name
    #[serde(alias = "name")]
    pub title: String,
    pub slug: String,
    pub description: Option<String>,
    pub seo_title: Option<String>,
    pub seo_description: Option<String>,
}

impl TranslationInput {
    fn validate(&self) -> Result<(), rcommerce_core::Error> {
        let title = self.title.trim();
        if title.is_empty() || title.chars().count() > 255 {
            return Err(rcommerce_core::Error::validation(
                "Title must be 1-255 characters",
            ));
        }
        if !validate_slug(&self.slug) {
            return Err(rcommerce_core::Error::validation(
                "Slug must be lowercase letters, digits and single hyphens (max 255)",
            ));
        }
        if self
            .seo_title
            .as_deref()
            .is_some_and(|s| s.chars().count() > 255)
        {
            return Err(rcommerce_core::Error::validation(
                "SEO title must be at most 255 characters",
            ));
        }
        Ok(())
    }
}

fn path_locale(locale: &str) -> Result<String, rcommerce_core::Error> {
    normalize_locale(locale).ok_or_else(|| {
        rcommerce_core::Error::validation("Locale must be a 2-3 letter language code")
    })
}

/// Reading translations: admins, and staff who read products
fn require_product_read(auth: &JwtAuth) -> Result<(), rcommerce_core::Error> {
    if auth.can_read(Resource::Products) {
        Ok(())
    } else {
        Err(rcommerce_core::Error::forbidden("Admin access required"))
    }
}

/// List a product's translations (admins, and staff who read products)
pub async fn list_product_translations(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    require_product_read(&auth)?;
    let translations = CatalogI18nRepository::new(state.db.pool().clone())
        .all_product_translations(id)
        .await?;
    Ok(Json(serde_json::json!({ "translations": translations })))
}

/// Create or replace a product translation (admins, and staff with `products:write`)
pub async fn put_product_translation(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path((id, locale)): Path<(Uuid, String)>,
    Json(input): Json<TranslationInput>,
) -> Result<Json<ProductTranslation>, rcommerce_core::Error> {
    require_product_write(&auth)?;
    input.validate()?;
    let translation = ProductTranslation {
        product_id: id,
        locale: path_locale(&locale)?,
        title: input.title.trim().to_string(),
        slug: input.slug,
        description: input.description,
        seo_title: input.seo_title,
        seo_description: input.seo_description,
    };
    let saved = CatalogI18nRepository::new(state.db.pool().clone())
        .upsert_product_translation(&translation)
        .await?;
    reindex_in_background(&state, vec![id]);
    Ok(Json(saved))
}

/// Delete a product translation (admins, and staff with `products:write`)
pub async fn delete_product_translation(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path((id, locale)): Path<(Uuid, String)>,
) -> Result<StatusCode, rcommerce_core::Error> {
    require_product_write(&auth)?;
    let deleted = CatalogI18nRepository::new(state.db.pool().clone())
        .delete_product_translation(id, &path_locale(&locale)?)
        .await?;
    reindex_in_background(&state, vec![id]);
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(rcommerce_core::Error::not_found("Translation not found"))
    }
}

/// Create or replace a category translation (admins, and staff with `products:write`)
pub async fn put_category_translation(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path((id, locale)): Path<(Uuid, String)>,
    Json(input): Json<TranslationInput>,
) -> Result<Json<CategoryTranslation>, rcommerce_core::Error> {
    require_product_write(&auth)?;
    input.validate()?;
    let translation = CategoryTranslation {
        category_id: id,
        locale: path_locale(&locale)?,
        name: input.title.trim().to_string(),
        slug: input.slug,
        description: input.description,
        seo_title: input.seo_title,
        seo_description: input.seo_description,
    };
    let saved = CatalogI18nRepository::new(state.db.pool().clone())
        .upsert_category_translation(&translation)
        .await?;
    Ok(Json(saved))
}

/// Delete a category translation (admins, and staff with `products:write`)
pub async fn delete_category_translation(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path((id, locale)): Path<(Uuid, String)>,
) -> Result<StatusCode, rcommerce_core::Error> {
    require_product_write(&auth)?;
    let deleted = CatalogI18nRepository::new(state.db.pool().clone())
        .delete_category_translation(id, &path_locale(&locale)?)
        .await?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(rcommerce_core::Error::not_found("Translation not found"))
    }
}

/// Router for admin product routes (requires admin middleware to be applied by caller)
pub fn admin_router() -> Router<AppState> {
    Router::new()
        .route("/products", post(create_product))
        .route("/products/{id}", put(update_product).delete(delete_product))
        .route(
            "/products/{id}/translations",
            get(list_product_translations),
        )
        .route(
            "/products/{id}/translations/{locale}",
            put(put_product_translation).delete(delete_product_translation),
        )
        .route(
            "/categories/{id}/translations/{locale}",
            put(put_category_translation).delete(delete_category_translation),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_option_label_race_pack() {
        assert_eq!(
            pack_option_label("Big Mitty Race Pack (16 sets)", "Big Mitty"),
            "Race Pack"
        );
        assert_eq!(pack_option_label("McFLY RACE PACK", "McFly"), "Race Pack");
    }

    #[test]
    fn pack_option_label_party_pack() {
        assert_eq!(
            pack_option_label("Big Mitty Party Pack", "Big Mitty"),
            "Party Pack"
        );
        assert_eq!(pack_option_label("McFly 大礼包", "McFly"), "Party Pack");
        assert_eq!(
            pack_option_label("Party Pack - McFly", "McFly"),
            "Party Pack"
        );
    }

    #[test]
    fn pack_option_label_strips_base_title() {
        assert_eq!(
            pack_option_label("Big Mitty - 4 Pack", "Big Mitty"),
            "4 Pack"
        );
        assert_eq!(pack_option_label("McFly Value Pack", "McFly"), "Value Pack");
    }

    #[test]
    fn drafts_are_visible_to_admins_only() {
        let customer = JwtAuth {
            customer_id: uuid::Uuid::new_v4(),
            email: "c@example.com".to_string(),
            permissions: vec!["read".to_string()],
            ..Default::default()
        };
        let admin = JwtAuth {
            permissions: vec!["read".to_string(), "write".to_string(), "admin".to_string()],
            ..customer.clone()
        };
        assert!(product_visible(true, None));
        assert!(product_visible(true, Some(&customer)));
        assert!(!product_visible(false, None));
        assert!(!product_visible(false, Some(&customer)));
        assert!(product_visible(false, Some(&admin)));
    }

    #[test]
    fn requested_locale_uses_the_language_subtag() {
        assert_eq!(requested_locale(Some("fr-BE")).as_deref(), Some("fr"));
        assert_eq!(requested_locale(Some("not a locale")), None);
        assert_eq!(requested_locale(None), None);
    }

    #[test]
    fn product_changes_need_products_write() {
        let with = |permissions: &[&str]| JwtAuth {
            customer_id: uuid::Uuid::new_v4(),
            email: "s@example.com".to_string(),
            permissions: permissions.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        assert!(require_product_write(&with(&["read", "write", "admin"])).is_ok());
        assert!(require_product_write(&with(&["products:write"])).is_ok());
        assert!(require_product_write(&with(&["products:read", "reports:read"])).is_err());
        assert!(require_product_write(&with(&[])).is_err());
    }

    #[test]
    fn cost_price_is_visible_to_admins_only() {
        let customer = JwtAuth {
            customer_id: uuid::Uuid::new_v4(),
            email: "c@example.com".to_string(),
            permissions: vec!["read".to_string()],
            ..Default::default()
        };
        let admin = JwtAuth {
            permissions: vec!["read".to_string(), "write".to_string(), "admin".to_string()],
            ..customer.clone()
        };
        assert!(!cost_price_visible(None));
        assert!(!cost_price_visible(Some(&customer)));
        assert!(cost_price_visible(Some(&admin)));
    }

    #[test]
    fn pack_option_label_fallback() {
        assert_eq!(pack_option_label("Big Mitty", "Big Mitty"), "Pack");
        assert_eq!(pack_option_label("McFly -", "McFly"), "Pack");
    }
}
