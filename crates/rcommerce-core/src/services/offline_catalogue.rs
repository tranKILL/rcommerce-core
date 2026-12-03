//! The catalogue as apps keep it for offline use: every active product (one
//! row per active variant, or one for a product without variants) with its
//! codes, title in one language, price excl. VAT, first picture and main
//! category. The same facts the product pages show; no stock.
//!
//! The version is a hash of exactly these facts, so it changes when what an
//! app stores changes, and not on every sale (stock changes touch
//! `products.updated_at`). Computing it reads every row, so the public
//! route goes through [`VersionCache`].

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{FromRow, PgPool};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{Error, Result};

/// The most rows one page holds
pub const MAX_PAGE: i64 = 2_000;

/// One product or variant
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct OfflineItem {
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub sku: Option<String>,
    pub gtin: Option<String>,
    pub title: String,
    pub variant_title: Option<String>,
    /// Price excl. VAT
    pub price: Decimal,
    pub currency: String,
    pub slug: String,
    pub image: Option<String>,
    pub category: Option<String>,
}

/// The catalogue's version and size
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct OfflineVersion {
    pub version: String,
    pub count: i64,
}

/// A page of the catalogue; `next` continues it (none on the last page)
#[derive(Debug, Clone, Serialize)]
pub struct OfflinePage {
    pub items: Vec<OfflineItem>,
    pub next: Option<String>,
}

/// The rows, in `$1`'s language (base texts when untranslated)
const ITEMS: &str = "WITH items AS ( \
     SELECT p.id AS product_id, v.id AS variant_id, COALESCE(v.sku, p.sku) AS sku, \
            COALESCE(v.gtin, p.gtin) AS gtin, COALESCE(pt.title, p.title) AS title, \
            v.title AS variant_title, COALESCE(v.price, p.price) AS price, \
            p.currency::text AS currency, COALESCE(pt.slug, p.slug) AS slug, \
            (SELECT i.src FROM product_images i WHERE i.product_id = p.id \
             ORDER BY (i.variant_id IS NOT DISTINCT FROM v.id) DESC, i.position LIMIT 1) AS image, \
            (SELECT COALESCE(ct.name, c.name) FROM product_category_relations r \
             JOIN product_categories c ON c.id = r.category_id \
             LEFT JOIN category_translations ct ON ct.category_id = c.id AND ct.locale = $1 \
             WHERE r.product_id = p.id ORDER BY r.is_primary DESC, c.sort_order, c.name LIMIT 1) AS category \
     FROM products p \
     LEFT JOIN product_translations pt ON pt.product_id = p.id AND pt.locale = $1 \
     LEFT JOIN product_variants v ON v.product_id = p.id AND v.is_active \
     WHERE p.is_active)";

/// The nil id stands for "no variant" in cursors and ordering
const NO_VARIANT: Uuid = Uuid::nil();

/// The catalogue's version in `locale` (each row's fields hashed in place:
/// a record's text keeps NULLs apart from empty or moved values)
pub async fn version(pool: &PgPool, locale: &str) -> Result<OfflineVersion> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ITEMS} SELECT COALESCE(md5(string_agg(row(product_id, variant_id, sku, \
                gtin, title, variant_title, price, currency, slug, image, category)::text, chr(30) \
                ORDER BY product_id, COALESCE(variant_id, $2))), md5('')) AS version, \
                COUNT(*) AS count FROM items"
    )))
    .bind(locale)
    .bind(NO_VARIANT)
    .fetch_one(pool)
    .await?)
}

/// A cached version is recomputed after this long even if the stamp did not
/// move (the stamp misses some changes, such as a renamed category link)
const VERSION_MAX_AGE: Duration = Duration::from_secs(600);

/// Within this long of its last check, a version is answered without any
/// query (every stock movement touches `products.updated_at`, so the stamp
/// moves with each sale: this bounds the recomputations too)
const VERSION_MIN_AGE: Duration = Duration::from_secs(30);

/// What moves when the catalogue does, cheap to read (unlike the version,
/// which reads and hashes every row): the newest edit and the row count of
/// each table the items come from
const STAMP: &str = "SELECT concat_ws('|', \
       (SELECT max(updated_at) FROM products), (SELECT count(*) FROM products), \
       (SELECT max(updated_at) FROM product_variants), (SELECT count(*) FROM product_variants), \
       (SELECT max(updated_at) FROM product_images), (SELECT count(*) FROM product_images), \
       (SELECT max(updated_at) FROM product_translations), \
       (SELECT count(*) FROM product_translations), \
       (SELECT max(updated_at) FROM product_categories), \
       (SELECT max(updated_at) FROM category_translations), \
       (SELECT max(created_at) FROM product_category_relations), \
       (SELECT count(*) FROM product_category_relations))";

/// The languages with translations (any other shows the base texts)
const TRANSLATED: &str = "SELECT DISTINCT locale FROM product_translations \
     UNION SELECT DISTINCT locale FROM category_translations";

/// The catalogue's versions per language, kept until the catalogue changes:
/// the version is public, and computing it reads every row. Languages
/// without translations show the base texts and share one entry, so the
/// cache stays as small as the store's languages.
pub struct VersionCache {
    min_age: Duration,
    inner: Mutex<Cached>,
}

#[derive(Default)]
struct Cached {
    translated: Option<(Instant, Vec<String>)>,
    versions: HashMap<String, CachedVersion>,
}

struct CachedVersion {
    stamp: String,
    computed: Instant,
    checked: Instant,
    version: OfflineVersion,
}

impl Default for VersionCache {
    fn default() -> Self {
        Self::with_min_age(VERSION_MIN_AGE)
    }
}

impl VersionCache {
    /// A cache that answers without any query within `min_age` of a check
    /// (tests use zero, to see each change at once)
    pub fn with_min_age(min_age: Duration) -> Self {
        Self {
            min_age,
            inner: Mutex::new(Cached::default()),
        }
    }

    /// The catalogue's version in `locale`, computed again only when the
    /// catalogue's stamp moved (or the entry is ten minutes old)
    pub async fn version(&self, pool: &PgPool, locale: &str) -> Result<OfflineVersion> {
        let mut cached = self.inner.lock().await;
        let key = if self
            .translated(&mut cached, pool)
            .await?
            .iter()
            .any(|l| l == locale)
        {
            locale.to_string()
        } else {
            String::new()
        };
        if let Some(entry) = cached.versions.get_mut(&key) {
            if entry.checked.elapsed() < self.min_age {
                return Ok(entry.version.clone());
            }
        }
        let stamp: String = sqlx::query_scalar(STAMP).fetch_one(pool).await?;
        if let Some(entry) = cached.versions.get_mut(&key) {
            if entry.stamp == stamp && entry.computed.elapsed() < VERSION_MAX_AGE {
                entry.checked = Instant::now();
                return Ok(entry.version.clone());
            }
        }
        let fresh = version(pool, locale).await?;
        let now = Instant::now();
        let entry = CachedVersion {
            stamp,
            computed: now,
            checked: now,
            version: fresh.clone(),
        };
        cached.versions.insert(key, entry);
        Ok(fresh)
    }

    /// The languages with translations, read again after `min_age`
    async fn translated<'a>(&self, cached: &'a mut Cached, pool: &PgPool) -> Result<&'a [String]> {
        let stale = cached
            .translated
            .as_ref()
            .map_or(true, |(at, _)| at.elapsed() >= self.min_age);
        if stale {
            let locales: Vec<String> = sqlx::query_scalar(TRANSLATED).fetch_all(pool).await?;
            cached.translated = Some((Instant::now(), locales));
        }
        Ok(cached
            .translated
            .as_ref()
            .map(|(_, locales)| locales.as_slice())
            .unwrap_or_default())
    }
}

/// Up to `limit` rows after the cursor `after` (from the previous page's `next`)
pub async fn page(
    pool: &PgPool,
    locale: &str,
    after: Option<&str>,
    limit: i64,
) -> Result<OfflinePage> {
    let limit = limit.clamp(1, MAX_PAGE);
    let (after_product, after_variant) = match after {
        Some(cursor) => parse_cursor(cursor)?,
        None => (NO_VARIANT, NO_VARIANT),
    };
    let items: Vec<OfflineItem> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ITEMS} SELECT * FROM items \
         WHERE ($2::uuid = $4 AND $3::uuid = $4 AND $5) \
            OR (product_id, COALESCE(variant_id, $4)) > ($2, $3) \
         ORDER BY product_id, COALESCE(variant_id, $4) LIMIT $6"
    )))
    .bind(locale)
    .bind(after_product)
    .bind(after_variant)
    .bind(NO_VARIANT)
    .bind(after.is_none())
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let next = (items.len() as i64 == limit)
        .then(|| items.last().map(cursor_of))
        .flatten();
    Ok(OfflinePage { items, next })
}

/// The cursor after an item: `<product id>.<variant id or nil>`
fn cursor_of(item: &OfflineItem) -> String {
    format!(
        "{}.{}",
        item.product_id.simple(),
        item.variant_id.unwrap_or(NO_VARIANT).simple()
    )
}

/// The two ids of a cursor
fn parse_cursor(cursor: &str) -> Result<(Uuid, Uuid)> {
    let bad = || Error::validation("after: not a cursor from a previous page");
    let (product, variant) = cursor.split_once('.').ok_or_else(bad)?;
    let product = Uuid::parse_str(product).map_err(|_| bad())?;
    let variant = Uuid::parse_str(variant).map_err(|_| bad())?;
    Ok((product, variant))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_reject_garbage() {
        let item = OfflineItem {
            product_id: Uuid::new_v4(),
            variant_id: None,
            sku: None,
            gtin: None,
            title: String::new(),
            variant_title: None,
            price: Decimal::ZERO,
            currency: "EUR".into(),
            slug: String::new(),
            image: None,
            category: None,
        };
        let cursor = cursor_of(&item);
        assert_eq!(
            parse_cursor(&cursor).unwrap(),
            (item.product_id, NO_VARIANT)
        );
        assert!(parse_cursor("nope").is_err());
        assert!(parse_cursor("a.b").is_err());
    }
}
