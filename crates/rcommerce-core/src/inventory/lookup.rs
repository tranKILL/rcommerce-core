//! Staff lookup: the product or variant a scanned or typed code names (its
//! GTIN in any of its 8/12/13/14-digit forms, or its SKU), with its stock in
//! every active location. Unlike the till lookup, no till session is needed.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::services::pos::lookup::{gtin13, gtin13_sql};
use crate::Result;

/// A product or variant found by its code
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct CodeHit {
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub title: String,
    pub variant_title: Option<String>,
    pub sku: Option<String>,
    pub gtin: Option<String>,
    /// Catalogue price excl. VAT
    pub price: Decimal,
    pub is_active: bool,
    /// The first picture's address
    pub image: Option<String>,
}

/// Stock of the item at one location
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct LocationStock {
    pub location_id: Uuid,
    pub location_code: String,
    pub location_name: String,
    /// Free stock (what can still be sold)
    pub available: i32,
    /// Committed to orders, still on the shelf
    pub reserved: i32,
    /// On its way (transfers shipped to this location)
    pub incoming: i32,
    pub last_counted_at: Option<DateTime<Utc>>,
}

/// The item and its stock in every active location
#[derive(Debug, Clone, Serialize)]
pub struct StockLookup {
    pub product: CodeHit,
    pub stock: Vec<LocationStock>,
}

/// What `code` names, with its stock everywhere; `None` when nothing matches
pub async fn find(pool: &PgPool, code: &str) -> Result<Option<StockLookup>> {
    let code = code.trim();
    if code.is_empty() {
        return Ok(None);
    }
    let Some(product) = item(pool, code).await? else {
        return Ok(None);
    };
    let stock = stock_everywhere(pool, product.product_id, product.variant_id).await?;
    Ok(Some(StockLookup { product, stock }))
}

/// A variant first (its own GTIN or SKU), then a product; active ones first
async fn item(pool: &PgPool, code: &str) -> Result<Option<CodeHit>> {
    let hit = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH found AS ( \
           SELECT v.product_id, v.id AS variant_id, v.title AS variant_title, v.sku, v.gtin, \
                  COALESCE(v.price, p.price) AS price, 0 AS rank \
           FROM product_variants v JOIN products p ON p.id = v.product_id \
           WHERE v.is_active AND ((v.gtin IS NOT NULL AND {v_gtin} = $1) \
                 OR lower(v.sku) = lower($2)) \
           UNION ALL \
           SELECT p.id, NULL, NULL, p.sku, p.gtin, p.price, 1 FROM products p \
           WHERE (p.gtin IS NOT NULL AND {p_gtin} = $1) OR lower(p.sku) = lower($2)) \
         SELECT f.product_id, f.variant_id, p.title, f.variant_title, f.sku, f.gtin, f.price, \
                p.is_active, \
                (SELECT i.src FROM product_images i WHERE i.product_id = f.product_id \
                 ORDER BY (i.variant_id IS NOT DISTINCT FROM f.variant_id) DESC, i.position \
                 LIMIT 1) AS image \
         FROM found f JOIN products p ON p.id = f.product_id \
         ORDER BY f.rank, p.is_active DESC LIMIT 1",
        v_gtin = gtin13_sql("v.gtin"),
        p_gtin = gtin13_sql("p.gtin"),
    )))
    .bind(gtin13(code))
    .bind(code)
    .fetch_optional(pool)
    .await?;
    Ok(hit)
}

/// Stock of a product (or variant) in every active location, zero where it
/// has none; by location name (one row per location, as elsewhere: the
/// first level row when a simple product has two)
async fn stock_everywhere(
    pool: &PgPool,
    product: Uuid,
    variant: Option<Uuid>,
) -> Result<Vec<LocationStock>> {
    let rows = sqlx::query_as(
        "SELECT l.id AS location_id, l.code AS location_code, l.name AS location_name, \
                COALESCE(lv.available_quantity, 0) AS available, \
                COALESCE(lv.reserved_quantity, 0) AS reserved, \
                COALESCE(lv.incoming_quantity, 0) AS incoming, lv.last_counted_at \
         FROM inventory_locations l \
         LEFT JOIN LATERAL (SELECT available_quantity, reserved_quantity, incoming_quantity, \
                last_counted_at FROM inventory_levels \
              WHERE location_id = l.id AND product_id = $1 \
                AND variant_id IS NOT DISTINCT FROM $2 ORDER BY created_at, id LIMIT 1) lv ON true \
         WHERE l.is_active \
         ORDER BY l.name, l.code",
    )
    .bind(product)
    .bind(variant)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
