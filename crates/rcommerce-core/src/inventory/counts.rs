//! Stock counts: staff scan what is on the shelf at one location (one open
//! count per location). Each scan also notes what the books said at that
//! moment: free plus reserved stock, since goods reserved for orders are still
//! on the shelf. The line's difference is against that figure, so stock that
//! moves after an item was counted (a sale, a delivery) is not mistaken for a
//! counting gain or loss. Applying the count books every difference (reason
//! `count`) in one transaction, with the items locked; it is refused while a
//! line would leave fewer units than orders reserve, which staff must sort out
//! first.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::inventory::stock_admin::{apply_change, lock_keys, MovementNote, StockKey};
use crate::inventory::tracking::StockMovementType;
use crate::{Error, Result};

/// The most units one line holds
const MAX_COUNTED: i32 = 1_000_000;

/// A count to start
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCount {
    pub location_id: Uuid,
    pub note: Option<String>,
}

/// How a scan changes a line
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CountMode {
    /// Add the quantity (a scan adds 1; a negative quantity undoes scans)
    Add,
    /// Replace the line's quantity (typed by staff)
    Set,
}

/// A scan or a typed quantity
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountLineInput {
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub quantity: i32,
    pub mode: CountMode,
}

/// One counted item
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct CountLine {
    pub id: Uuid,
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub sku: Option<String>,
    pub title: String,
    pub variant_title: Option<String>,
    pub counted: i32,
    /// Units on the books (free + reserved) when the line was last counted
    pub expected: i32,
    /// Units reserved for orders now
    pub reserved: i32,
    /// Free units now (what applying the difference changes)
    #[serde(skip_serializing)]
    pub available: i32,
    pub difference: i32,
    pub counted_at: DateTime<Utc>,
}

/// A count with its lines
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Count {
    pub id: Uuid,
    pub location_id: Uuid,
    pub location_name: String,
    pub status: String,
    pub note: Option<String>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    #[sqlx(skip)]
    pub lines: Vec<CountLine>,
}

/// Filters of the count list
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CountFilter {
    pub location_id: Option<Uuid>,
    pub status: Option<String>,
}

const HEAD: &str = "SELECT c.id, c.location_id, l.name AS location_name, c.status, c.note, \
     c.created_by, c.created_at, c.closed_at \
     FROM stock_counts c JOIN inventory_locations l ON l.id = c.location_id";

/// Lines with the books' figures at their last scan, and stock now
const LINES: &str = "SELECT cl.id, cl.product_id, cl.variant_id, COALESCE(v.sku, p.sku) AS sku, \
     p.title, v.title AS variant_title, cl.counted, \
     COALESCE(cl.expected, lv.available_quantity + lv.reserved_quantity, 0) AS expected, \
     COALESCE(lv.reserved_quantity, 0) AS reserved, \
     COALESCE(lv.available_quantity, 0) AS available, \
     cl.counted - COALESCE(cl.expected, lv.available_quantity + lv.reserved_quantity, 0) AS difference, \
     cl.counted_at \
     FROM stock_count_lines cl JOIN stock_counts c ON c.id = cl.count_id \
     JOIN products p ON p.id = cl.product_id \
     LEFT JOIN product_variants v ON v.id = cl.variant_id \
     LEFT JOIN LATERAL (SELECT available_quantity, reserved_quantity FROM inventory_levels \
          WHERE product_id = cl.product_id AND variant_id IS NOT DISTINCT FROM cl.variant_id \
            AND location_id = c.location_id ORDER BY created_at, id LIMIT 1) lv ON true \
     WHERE cl.count_id = $1";

/// The count store
#[derive(Clone)]
pub struct Counts {
    pool: PgPool,
}

impl Counts {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Start a count at a location (409 when one is already open there)
    pub async fn create(&self, input: &NewCount, actor: Uuid) -> Result<Count> {
        if input
            .note
            .as_deref()
            .is_some_and(|n| n.chars().count() > 500)
        {
            return Err(Error::validation("note: at most 500 characters"));
        }
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM inventory_locations WHERE id = $1 AND is_active)",
        )
        .bind(input.location_id)
        .fetch_one(&self.pool)
        .await?;
        if !active {
            return Err(Error::not_found("Location not found"));
        }
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO stock_counts (location_id, note, created_by) VALUES ($1, $2, $3) \
             ON CONFLICT (location_id) WHERE status = 'open' DO NOTHING RETURNING id",
        )
        .bind(input.location_id)
        .bind(
            input
                .note
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty()),
        )
        .bind(actor)
        .fetch_optional(&self.pool)
        .await?;
        let id = id.ok_or_else(|| conflict("a count is already open at this location"))?;
        self.get(id)
            .await?
            .ok_or_else(|| Error::not_found("Count not found"))
    }

    /// One count with its lines
    pub async fn get(&self, id: Uuid) -> Result<Option<Count>> {
        let head: Option<Count> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("{HEAD} WHERE c.id = $1")))
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        let Some(mut count) = head else {
            return Ok(None);
        };
        count.lines = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{LINES} ORDER BY p.title, cl.id"
        )))
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(Some(count))
    }

    /// Counts, newest first (without their lines)
    pub async fn list(&self, filter: &CountFilter) -> Result<Vec<Count>> {
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{HEAD} WHERE ($1::uuid IS NULL OR c.location_id = $1) \
             AND ($2::text IS NULL OR c.status = $2) ORDER BY c.created_at DESC LIMIT 100"
        )))
        .bind(filter.location_id)
        .bind(filter.status.as_deref())
        .fetch_all(&self.pool)
        .await?)
    }

    /// Record a scan or a typed quantity on an open count
    pub async fn count_line(
        &self,
        id: Uuid,
        input: &CountLineInput,
        actor: Uuid,
    ) -> Result<CountLine> {
        check_quantity(input)?;
        let mut tx = self.pool.begin().await?;
        let location = lock_open(&mut tx, id).await?;
        // `expected`: the books (free + reserved) at this scan
        let line: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO stock_count_lines (count_id, product_id, variant_id, counted, expected, counted_by) \
             SELECT $1, p.id, $3, GREATEST($4, 0), \
                    COALESCE((SELECT available_quantity + reserved_quantity FROM inventory_levels \
                              WHERE product_id = p.id AND variant_id IS NOT DISTINCT FROM $3 \
                                AND location_id = $8 ORDER BY created_at, id LIMIT 1), 0), $6 \
             FROM products p WHERE p.id = $2 \
               AND ($3::uuid IS NULL OR EXISTS (SELECT 1 FROM product_variants v \
                    WHERE v.id = $3 AND v.product_id = p.id)) \
             ON CONFLICT (count_id, product_id, COALESCE(variant_id, '00000000-0000-0000-0000-000000000000'::uuid)) \
             DO UPDATE SET counted = CASE WHEN $5 THEN LEAST(GREATEST(stock_count_lines.counted + $4, 0), $7) \
                                          ELSE EXCLUDED.counted END, \
                           expected = EXCLUDED.expected, \
                           counted_by = EXCLUDED.counted_by, counted_at = NOW() \
             RETURNING id",
        )
        .bind(id)
        .bind(input.product_id)
        .bind(input.variant_id)
        .bind(input.quantity)
        .bind(input.mode == CountMode::Add)
        .bind(actor)
        .bind(MAX_COUNTED)
        .bind(location)
        .fetch_optional(&mut *tx)
        .await?;
        let line = line
            .ok_or_else(|| Error::not_found(format!("Product {} not found", input.product_id)))?;
        tx.commit().await?;
        let found: CountLine =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("{LINES} AND cl.id = $2")))
                .bind(id)
                .bind(line)
                .fetch_one(&self.pool)
                .await?;
        Ok(found)
    }

    /// Book every difference and close the count (409 while a line would
    /// leave fewer units than orders reserve, naming those lines)
    pub async fn apply(&self, id: Uuid, actor: Uuid) -> Result<Count> {
        let mut tx = self.pool.begin().await?;
        let location = lock_open(&mut tx, id).await?;
        let items: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT product_id, variant_id FROM stock_count_lines WHERE count_id = $1",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        lock_keys(
            &mut tx,
            items.into_iter().map(|(product_id, variant_id)| StockKey {
                product_id,
                variant_id,
                location_id: location,
            }),
        )
        .await?;
        let lines: Vec<CountLine> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{LINES} ORDER BY p.title, cl.id"
        )))
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        refuse_below_reserved(&lines)?;
        let note = MovementNote {
            reason: Some("count".to_string()),
            reference: Some(format!("count {}", &id.simple().to_string()[..8])),
            actor: Some(actor),
            ..Default::default()
        };
        for line in &lines {
            book_line(&mut tx, location, line, &note).await?;
        }
        close(&mut tx, id, "applied", actor).await?;
        tx.commit().await?;
        self.get(id)
            .await?
            .ok_or_else(|| Error::not_found("Count not found"))
    }

    /// Close an open count without booking anything
    pub async fn cancel(&self, id: Uuid, actor: Uuid) -> Result<Count> {
        let mut tx = self.pool.begin().await?;
        lock_open(&mut tx, id).await?;
        close(&mut tx, id, "cancelled", actor).await?;
        tx.commit().await?;
        self.get(id)
            .await?
            .ok_or_else(|| Error::not_found("Count not found"))
    }
}

/// A 409 Conflict
fn conflict(message: impl Into<String>) -> Error {
    Error::HttpError(http::StatusCode::CONFLICT, message.into())
}

/// Added quantities stay within ±1,000,000; set ones between 0 and 1,000,000
fn check_quantity(input: &CountLineInput) -> Result<()> {
    let ok = match input.mode {
        CountMode::Add => input.quantity != 0 && input.quantity.abs() <= MAX_COUNTED,
        CountMode::Set => (0..=MAX_COUNTED).contains(&input.quantity),
    };
    if ok {
        Ok(())
    } else {
        Err(Error::validation(
            "quantity: a count is between 0 and 1000000",
        ))
    }
}

/// Lock the count; it must be open (409 otherwise). Returns its location.
async fn lock_open(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Uuid> {
    let row: Option<(String, Uuid)> =
        sqlx::query_as("SELECT status, location_id FROM stock_counts WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
    let (status, location) = row.ok_or_else(|| Error::not_found("Count not found"))?;
    if status != "open" {
        return Err(conflict(format!("the count is {status}")));
    }
    Ok(location)
}

/// Lines whose difference would leave fewer units than orders reserve (free
/// stock below zero) cannot be booked
fn refuse_below_reserved(lines: &[CountLine]) -> Result<()> {
    let short: Vec<String> = lines
        .iter()
        .filter(|l| i64::from(l.available) + i64::from(l.difference) < 0)
        .map(|l| {
            format!(
                "{} ({}): {} counted, {} reserved",
                l.title, l.product_id, l.counted, l.reserved
            )
        })
        .collect();
    if short.is_empty() {
        return Ok(());
    }
    Err(conflict(format!(
        "fewer units than orders reserve; check these lines first: {}",
        short.join("; ")
    )))
}

/// Book one line's difference, store what the books said, mark it counted
async fn book_line(
    tx: &mut Transaction<'_, Postgres>,
    location: Uuid,
    line: &CountLine,
    note: &MovementNote,
) -> Result<()> {
    let key = StockKey {
        product_id: line.product_id,
        variant_id: line.variant_id,
        location_id: location,
    };
    if line.difference != 0 {
        let movement = if line.difference > 0 {
            StockMovementType::In
        } else {
            StockMovementType::Out
        };
        apply_change(tx, key, line.difference, movement, note).await?;
    }
    sqlx::query("UPDATE stock_count_lines SET expected = $2 WHERE id = $1")
        .bind(line.id)
        .bind(line.expected)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE inventory_levels SET last_counted_at = NOW() WHERE product_id = $1 \
         AND variant_id IS NOT DISTINCT FROM $2 AND location_id = $3",
    )
    .bind(key.product_id)
    .bind(key.variant_id)
    .bind(key.location_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Close the count as `status`
async fn close(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    status: &str,
    actor: Uuid,
) -> Result<()> {
    sqlx::query(
        "UPDATE stock_counts SET status = $2, closed_by = $3, closed_at = NOW() WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(actor)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(quantity: i32, mode: CountMode) -> CountLineInput {
        CountLineInput {
            product_id: Uuid::nil(),
            variant_id: None,
            quantity,
            mode,
        }
    }

    #[test]
    fn quantities_stay_in_range() {
        assert!(check_quantity(&input(1, CountMode::Add)).is_ok());
        assert!(check_quantity(&input(-1, CountMode::Add)).is_ok());
        assert!(check_quantity(&input(0, CountMode::Add)).is_err());
        assert!(check_quantity(&input(0, CountMode::Set)).is_ok());
        assert!(check_quantity(&input(-1, CountMode::Set)).is_err());
        assert!(check_quantity(&input(1_000_001, CountMode::Set)).is_err());
    }

    #[test]
    fn lines_below_reserved_stock_are_named() {
        // 5 on the books at the scan, `reserved` of them held for orders
        let line = |counted, reserved| CountLine {
            id: Uuid::new_v4(),
            product_id: Uuid::new_v4(),
            variant_id: None,
            sku: None,
            title: "Sheet".into(),
            variant_title: None,
            counted,
            expected: 5,
            reserved,
            available: 5 - reserved,
            difference: counted - 5,
            counted_at: Utc::now(),
        };
        assert!(refuse_below_reserved(&[line(3, 3)]).is_ok());
        let short = line(1, 3);
        let err = refuse_below_reserved(&[short.clone()])
            .unwrap_err()
            .to_string();
        assert!(err.contains(&short.product_id.to_string()), "{err}");
    }
}
