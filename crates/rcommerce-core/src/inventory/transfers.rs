//! Stock moved between two locations. A transfer is prepared (`open`), then
//! `shipped` (out of the sender's free stock, counted as incoming at the
//! receiver), then `received` (into the receiver's free stock; a shortfall
//! stays visible on its line). Only an open transfer can be cancelled.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::inventory::stock_admin::{apply_change, lock_key, lock_keys, MovementNote, StockKey};
use crate::inventory::tracking::StockMovementType;
use crate::{Error, Result};

/// Most lines one transfer holds
const MAX_LINES: usize = 500;
/// Most units one line moves
const MAX_QUANTITY: i32 = 100_000;

/// One line of a new transfer
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferLineInput {
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub quantity: i32,
}

/// A transfer to prepare
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTransfer {
    pub from_location_id: Uuid,
    pub to_location_id: Uuid,
    pub note: Option<String>,
    pub lines: Vec<TransferLineInput>,
}

/// Units of one line that arrived
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceivedLine {
    pub line_id: Uuid,
    pub received: i32,
}

/// What arrived; lines not listed arrived in full
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiveInput {
    #[serde(default)]
    pub lines: Vec<ReceivedLine>,
}

/// One line of a transfer
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct TransferLine {
    pub id: Uuid,
    #[serde(skip)]
    pub transfer_id: Uuid,
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub sku: Option<String>,
    pub title: String,
    pub variant_title: Option<String>,
    pub quantity: i32,
    /// Units that arrived (none until received)
    pub received: Option<i32>,
}

/// A transfer with its lines
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Transfer {
    pub id: Uuid,
    pub number: String,
    pub from_location_id: Uuid,
    pub from_location_name: String,
    pub to_location_id: Uuid,
    pub to_location_name: String,
    pub status: String,
    pub note: Option<String>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub shipped_at: Option<DateTime<Utc>>,
    pub received_at: Option<DateTime<Utc>>,
    #[sqlx(skip)]
    pub lines: Vec<TransferLine>,
}

/// Filters of the transfer list
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TransferFilter {
    /// Transfers from or to this location
    pub location_id: Option<Uuid>,
    /// `in` (to the location) or `out` (from it); both when absent
    pub direction: Option<String>,
    pub status: Option<String>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

const HEAD: &str = "SELECT t.id, t.number, t.from_location_id, f.name AS from_location_name, \
     t.to_location_id, d.name AS to_location_name, t.status, t.note, t.created_by, \
     t.created_at, t.shipped_at, t.received_at \
     FROM stock_transfers t JOIN inventory_locations f ON f.id = t.from_location_id \
     JOIN inventory_locations d ON d.id = t.to_location_id";

/// The transfer store
#[derive(Clone)]
pub struct Transfers {
    pool: PgPool,
}

impl Transfers {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Prepare a transfer (lines of the same item are added up)
    pub async fn create(&self, input: &NewTransfer, actor: Uuid) -> Result<Transfer> {
        let lines = check_new(input)?;
        let mut tx = self.pool.begin().await?;
        check_locations(&mut tx, input.from_location_id, input.to_location_id).await?;
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO stock_transfers (number, from_location_id, to_location_id, note, created_by) \
             VALUES ('TR-' || lpad(nextval('stock_transfer_numbers')::text, 6, '0'), $1, $2, $3, $4) \
             RETURNING id",
        )
        .bind(input.from_location_id)
        .bind(input.to_location_id)
        .bind(input.note.as_deref().map(str::trim).filter(|n| !n.is_empty()))
        .bind(actor)
        .fetch_one(&mut *tx)
        .await?;
        for ((product, variant), quantity) in lines {
            insert_line(&mut tx, id, product, variant, quantity).await?;
        }
        tx.commit().await?;
        self.get(id)
            .await?
            .ok_or_else(|| Error::not_found("Transfer not found"))
    }

    /// One transfer with its lines
    pub async fn get(&self, id: Uuid) -> Result<Option<Transfer>> {
        let head: Option<Transfer> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("{HEAD} WHERE t.id = $1")))
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        let Some(mut transfer) = head else {
            return Ok(None);
        };
        transfer.lines = lines_of(&self.pool, &[id]).await?;
        Ok(Some(transfer))
    }

    /// Transfers, newest first, with their lines; and how many match
    pub async fn list(&self, filter: &TransferFilter) -> Result<(Vec<Transfer>, i64)> {
        let per_page = filter.per_page.unwrap_or(50).clamp(1, 200);
        let offset = (filter.page.unwrap_or(1).clamp(1, 10_000) - 1) * per_page;
        let (clause, direction) = list_clause(filter.direction.as_deref())?;
        let mut transfers: Vec<Transfer> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{HEAD} WHERE {clause} AND ($3::text IS NULL OR t.status = $3) \
             ORDER BY t.created_at DESC, t.id LIMIT $4 OFFSET $5"
        )))
        .bind(filter.location_id)
        .bind(direction)
        .bind(filter.status.as_deref())
        .bind(per_page)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM stock_transfers t WHERE {clause} \
             AND ($3::text IS NULL OR t.status = $3)"
        )))
        .bind(filter.location_id)
        .bind(direction)
        .bind(filter.status.as_deref())
        .fetch_one(&self.pool)
        .await?;
        let ids: Vec<Uuid> = transfers.iter().map(|t| t.id).collect();
        let mut lines: std::collections::HashMap<Uuid, Vec<TransferLine>> =
            std::collections::HashMap::new();
        for line in lines_of(&self.pool, &ids).await? {
            lines.entry(line.transfer_id).or_default().push(line);
        }
        for transfer in &mut transfers {
            transfer.lines = lines.remove(&transfer.id).unwrap_or_default();
        }
        Ok((transfers, total))
    }

    /// Ship an open transfer: free stock leaves the sender (refused when it
    /// lacks any line), the receiver counts it as incoming
    pub async fn ship(&self, id: Uuid, actor: Uuid) -> Result<Transfer> {
        let mut tx = self.pool.begin().await?;
        let (number, from, to) = lock_in_state(&mut tx, id, "open").await?;
        let note = transfer_note(&number, actor);
        let lines = lines_of(&mut *tx, &[id]).await?;
        lock_keys(
            &mut tx,
            lines.iter().flat_map(|l| {
                [from, to].map(|location_id| StockKey {
                    product_id: l.product_id,
                    variant_id: l.variant_id,
                    location_id,
                })
            }),
        )
        .await?;
        for line in lines {
            let out = StockKey {
                product_id: line.product_id,
                variant_id: line.variant_id,
                location_id: from,
            };
            apply_change(
                &mut tx,
                out,
                -line.quantity,
                StockMovementType::Transfer,
                &note,
            )
            .await?;
            let coming = StockKey {
                location_id: to,
                ..out
            };
            add_incoming(&mut tx, coming, line.quantity).await?;
        }
        sqlx::query(
            "UPDATE stock_transfers SET status = 'shipped', shipped_by = $2, shipped_at = NOW() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get(id)
            .await?
            .ok_or_else(|| Error::not_found("Transfer not found"))
    }

    /// Receive a shipped transfer: what arrived enters the receiver's free
    /// stock; nothing more is expected from it
    pub async fn receive(&self, id: Uuid, input: &ReceiveInput, actor: Uuid) -> Result<Transfer> {
        let mut tx = self.pool.begin().await?;
        let (number, _, to) = lock_in_state(&mut tx, id, "shipped").await?;
        let note = transfer_note(&number, actor);
        let lines = lines_of(&mut *tx, &[id]).await?;
        let arrived = arrived_per_line(&lines, &input.lines)?;
        lock_keys(
            &mut tx,
            lines.iter().map(|l| StockKey {
                product_id: l.product_id,
                variant_id: l.variant_id,
                location_id: to,
            }),
        )
        .await?;
        for line in &lines {
            let received = arrived[&line.id];
            let key = StockKey {
                product_id: line.product_id,
                variant_id: line.variant_id,
                location_id: to,
            };
            if received > 0 {
                apply_change(&mut tx, key, received, StockMovementType::Transfer, &note).await?;
            }
            add_incoming(&mut tx, key, -line.quantity).await?;
            sqlx::query("UPDATE stock_transfer_lines SET received = $2 WHERE id = $1")
                .bind(line.id)
                .bind(received)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "UPDATE stock_transfers SET status = 'received', received_by = $2, received_at = NOW() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get(id)
            .await?
            .ok_or_else(|| Error::not_found("Transfer not found"))
    }

    /// Cancel an open transfer (nothing has moved yet)
    pub async fn cancel(&self, id: Uuid) -> Result<Transfer> {
        let mut tx = self.pool.begin().await?;
        lock_in_state(&mut tx, id, "open").await?;
        sqlx::query("UPDATE stock_transfers SET status = 'cancelled' WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.get(id)
            .await?
            .ok_or_else(|| Error::not_found("Transfer not found"))
    }
}

/// The lines of a new transfer, added up per item; refused when the
/// locations are the same, or a line is empty or too large
fn check_new(input: &NewTransfer) -> Result<BTreeMap<(Uuid, Option<Uuid>), i32>> {
    if input.from_location_id == input.to_location_id {
        return Err(Error::validation(
            "a transfer goes between two different locations",
        ));
    }
    if input.lines.is_empty() || input.lines.len() > MAX_LINES {
        return Err(Error::validation("a transfer holds 1 to 500 lines"));
    }
    if input
        .note
        .as_deref()
        .is_some_and(|n| n.chars().count() > 500)
    {
        return Err(Error::validation("note: at most 500 characters"));
    }
    let mut lines = BTreeMap::new();
    for line in &input.lines {
        if !(1..=MAX_QUANTITY).contains(&line.quantity) {
            return Err(Error::validation("each quantity is between 1 and 100000"));
        }
        let total: &mut i32 = lines.entry((line.product_id, line.variant_id)).or_default();
        *total += line.quantity;
        if *total > MAX_QUANTITY {
            return Err(Error::validation(format!(
                "product {}: the lines of one item add up to at most 100000",
                line.product_id
            )));
        }
    }
    Ok(lines)
}

/// Both locations exist and are active
async fn check_locations(tx: &mut Transaction<'_, Postgres>, from: Uuid, to: Uuid) -> Result<()> {
    let found: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM inventory_locations WHERE id IN ($1, $2) AND is_active",
    )
    .bind(from)
    .bind(to)
    .fetch_one(&mut **tx)
    .await?;
    if found != 2 {
        return Err(Error::not_found("Location not found"));
    }
    Ok(())
}

/// One line; the item must exist (a variant of that product)
async fn insert_line(
    tx: &mut Transaction<'_, Postgres>,
    transfer: Uuid,
    product: Uuid,
    variant: Option<Uuid>,
    quantity: i32,
) -> Result<()> {
    let inserted = sqlx::query(
        "INSERT INTO stock_transfer_lines (transfer_id, product_id, variant_id, quantity) \
         SELECT $1, p.id, $3, $4 FROM products p WHERE p.id = $2 \
           AND ($3::uuid IS NULL OR EXISTS (SELECT 1 FROM product_variants v \
                WHERE v.id = $3 AND v.product_id = p.id))",
    )
    .bind(transfer)
    .bind(product)
    .bind(variant)
    .bind(quantity)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(Error::not_found(format!("Product {product} not found")));
    }
    Ok(())
}

/// The lines of these transfers, in the order they were added
async fn lines_of<'e, E>(executor: E, ids: &[Uuid]) -> Result<Vec<TransferLine>>
where
    E: sqlx::PgExecutor<'e>,
{
    Ok(sqlx::query_as(
        "SELECT l.id, l.transfer_id, l.product_id, l.variant_id, COALESCE(v.sku, p.sku) AS sku, \
                p.title, v.title AS variant_title, l.quantity, l.received \
         FROM stock_transfer_lines l JOIN products p ON p.id = l.product_id \
         LEFT JOIN product_variants v ON v.id = l.variant_id \
         WHERE l.transfer_id = ANY($1) ORDER BY p.title, l.id",
    )
    .bind(ids)
    .fetch_all(executor)
    .await?)
}

/// The WHERE clause of a list and the direction it binds as `$2`
fn list_clause(direction: Option<&str>) -> Result<(&'static str, &'static str)> {
    let clause = "($1::uuid IS NULL OR \
        ($2 IN ('in', 'both') AND t.to_location_id = $1) OR \
        ($2 IN ('out', 'both') AND t.from_location_id = $1))";
    match direction {
        None => Ok((clause, "both")),
        Some("in") => Ok((clause, "in")),
        Some("out") => Ok((clause, "out")),
        Some(_) => Err(Error::validation("direction is in or out")),
    }
}

/// Lock the transfer; it must be in `state` (409 otherwise). Returns its
/// number and locations.
async fn lock_in_state(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    state: &str,
) -> Result<(String, Uuid, Uuid)> {
    let row: Option<(String, String, Uuid, Uuid)> = sqlx::query_as(
        "SELECT status, number, from_location_id, to_location_id FROM stock_transfers \
         WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    let (status, number, from, to) = row.ok_or_else(|| Error::not_found("Transfer not found"))?;
    if status != state {
        return Err(Error::HttpError(
            http::StatusCode::CONFLICT,
            format!("the transfer is {status}"),
        ));
    }
    Ok((number, from, to))
}

/// The movement note of a transfer: reason `transfer`, its number as reference
fn transfer_note(number: &str, actor: Uuid) -> MovementNote {
    MovementNote {
        reason: Some("transfer".to_string()),
        reference: Some(number.to_string()),
        actor: Some(actor),
        ..Default::default()
    }
}

/// Units that arrived per line: as given (0 to the line's quantity), in full
/// when not given; unknown lines refused
fn arrived_per_line(lines: &[TransferLine], given: &[ReceivedLine]) -> Result<BTreeMap<Uuid, i32>> {
    let mut arrived: BTreeMap<Uuid, i32> = lines.iter().map(|l| (l.id, l.quantity)).collect();
    for entry in given {
        let Some(quantity) = lines
            .iter()
            .find(|l| l.id == entry.line_id)
            .map(|l| l.quantity)
        else {
            return Err(Error::validation(format!(
                "line {} is not on this transfer",
                entry.line_id
            )));
        };
        if !(0..=quantity).contains(&entry.received) {
            return Err(Error::validation(format!(
                "received is between 0 and {quantity}"
            )));
        }
        arrived.insert(entry.line_id, entry.received);
    }
    Ok(arrived)
}

/// Add `delta` to the units coming to a location (never below 0), under the
/// same lock as other stock changes of the key
async fn add_incoming(tx: &mut Transaction<'_, Postgres>, key: StockKey, delta: i32) -> Result<()> {
    lock_key(tx, key).await?;
    let updated = sqlx::query(
        "UPDATE inventory_levels SET incoming_quantity = GREATEST(0, incoming_quantity + $4), \
         updated_at = NOW() WHERE id = (SELECT id FROM inventory_levels WHERE product_id = $1 \
           AND variant_id IS NOT DISTINCT FROM $2 AND location_id = $3 ORDER BY created_at, id LIMIT 1)",
    )
    .bind(key.product_id)
    .bind(key.variant_id)
    .bind(key.location_id)
    .bind(delta)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() == 0 && delta > 0 {
        sqlx::query(
            "INSERT INTO inventory_levels (product_id, variant_id, location_id, incoming_quantity) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(key.product_id)
        .bind(key.variant_id)
        .bind(key.location_id)
        .bind(delta)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(quantity: i32) -> TransferLineInput {
        TransferLineInput {
            product_id: Uuid::nil(),
            variant_id: None,
            quantity,
        }
    }

    fn transfer(from: Uuid, to: Uuid, lines: Vec<TransferLineInput>) -> NewTransfer {
        NewTransfer {
            from_location_id: from,
            to_location_id: to,
            note: None,
            lines,
        }
    }

    #[test]
    fn new_transfers_need_two_locations_and_sensible_lines() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(check_new(&transfer(a, a, vec![line(1)])).is_err());
        assert!(check_new(&transfer(a, b, vec![])).is_err());
        assert!(check_new(&transfer(a, b, vec![line(0)])).is_err());
        assert!(check_new(&transfer(a, b, vec![line(100_001)])).is_err());
        let merged = check_new(&transfer(a, b, vec![line(2), line(3)])).unwrap();
        assert_eq!(merged.values().copied().collect::<Vec<_>>(), vec![5]);
        assert!(
            check_new(&transfer(a, b, vec![line(60_000), line(50_000)])).is_err(),
            "merged lines keep the limit"
        );
    }

    #[test]
    fn lines_arrive_in_full_unless_told_otherwise() {
        let make = |quantity| TransferLine {
            id: Uuid::new_v4(),
            transfer_id: Uuid::nil(),
            product_id: Uuid::nil(),
            variant_id: None,
            sku: None,
            title: String::new(),
            variant_title: None,
            quantity,
            received: None,
        };
        let lines = vec![make(8), make(4)];
        let given = [ReceivedLine {
            line_id: lines[0].id,
            received: 7,
        }];
        let arrived = arrived_per_line(&lines, &given).unwrap();
        assert_eq!((arrived[&lines[0].id], arrived[&lines[1].id]), (7, 4));
        let too_many = [ReceivedLine {
            line_id: lines[1].id,
            received: 5,
        }];
        assert!(arrived_per_line(&lines, &too_many).is_err());
        let unknown = [ReceivedLine {
            line_id: Uuid::new_v4(),
            received: 1,
        }];
        assert!(arrived_per_line(&lines, &unknown).is_err());
    }
}
