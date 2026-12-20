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

use std::sync::Arc;

use chrono::Utc;
use rust_decimal::Decimal;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use std::collections::HashMap;

use crate::{
    models::{
        cart_line_cap_message, AddToCartInput, Cart, CartItem, UpdateCartItemInput,
        MAX_CART_LINE_QUANTITY,
    },
    repository::{CouponRepository, Database},
    services::{
        cart_service::{BundleCartDetails, ProductDetails},
        loyalty_service,
        price_list_service::RepricedCart,
        promotion_service::{evaluate_cart, CartLineView, CartOutcome, CartPromotion},
        CouponService,
    },
    Error, Result,
};

pub(crate) struct PostgresCartMutation {
    db: Database,
    coupon_repo: Arc<dyn CouponRepository>,
    coupon_service: Arc<CouponService>,
}

impl PostgresCartMutation {
    pub(crate) fn new(
        db: Database,
        coupon_repo: Arc<dyn CouponRepository>,
        coupon_service: Arc<CouponService>,
    ) -> Self {
        Self {
            db,
            coupon_repo,
            coupon_service,
        }
    }

    pub(crate) async fn add_item(
        &self,
        cart_id: Uuid,
        input: AddToCartInput,
        product_details: ProductDetails,
    ) -> Result<CartItem> {
        if input.quantity <= 0 {
            return Err(Error::validation("Quantity must be greater than 0"));
        }

        let mut tx = self.db.pool().begin().await?;
        lock_cart(&mut tx, cart_id).await?;
        let items = lock_items(&mut tx, cart_id).await?;
        let existing = items.iter().find(|item| {
            item.product_id == input.product_id
                && item.variant_id == input.variant_id
                && gift_promotion(item).is_none()
        });

        if let Some(item) = existing {
            ensure_regular(item)?;
        }

        let requested = existing
            .map_or(0, |item| item.quantity)
            .checked_add(input.quantity)
            .ok_or_else(|| Error::validation("Quantity is too large"))?;
        ensure_line_cap(requested, &product_details.title)?;
        ensure_stock(
            &mut tx,
            input.product_id,
            input.variant_id,
            requested,
            product_details.pack_size,
            &product_details.title,
        )
        .await?;

        let item = match existing {
            Some(item) => update_quantity(&mut tx, item, requested).await?,
            None => {
                let mut item = CartItem {
                    id: Uuid::new_v4(),
                    cart_id,
                    product_id: input.product_id,
                    variant_id: input.variant_id,
                    quantity: input.quantity,
                    unit_price: product_details.unit_price,
                    original_price: product_details.original_price,
                    subtotal: Decimal::ZERO,
                    discount_amount: Decimal::ZERO,
                    total: Decimal::ZERO,
                    sku: product_details.sku,
                    title: product_details.title,
                    variant_title: product_details.variant_title,
                    image_url: product_details.image_url,
                    requires_shipping: product_details.requires_shipping,
                    is_gift_card: product_details.is_gift_card,
                    custom_attributes: input.custom_attributes,
                    promotion_ids: Vec::new(),
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                };
                ensure_regular(&item)?;
                item.calculate_totals();
                insert_item(&mut tx, &item).await?
            }
        };

        self.recalculate_tx(&mut tx, cart_id).await?;
        let item = find_item_by_id(&mut tx, item.id)
            .await?
            .ok_or_else(|| Error::not_found("Cart item not found"))?;
        tx.commit().await?;
        Ok(item)
    }

    pub(crate) async fn add_bundle_item(
        &self,
        cart_id: Uuid,
        bundle_product_id: Uuid,
        quantity: i32,
        bundle_details: BundleCartDetails,
    ) -> Result<Vec<CartItem>> {
        if quantity <= 0 {
            return Err(Error::validation("Quantity must be greater than 0"));
        }
        if bundle_details.components.is_empty() {
            return Err(Error::validation(
                "This bundle has no components configured",
            ));
        }

        let mut tx = self.db.pool().begin().await?;
        lock_cart(&mut tx, cart_id).await?;
        let items = lock_items(&mut tx, cart_id).await?;
        let parent = items
            .iter()
            .find(|item| item.product_id == bundle_product_id && item.variant_id.is_none());

        if let Some(item) = parent {
            ensure_bundle_parent(item, bundle_product_id)?;
        }
        let parent_quantity = parent
            .map_or(0, |item| item.quantity)
            .checked_add(quantity)
            .ok_or_else(|| Error::validation("Quantity is too large"))?;
        // The cap counts bundles ordered, not the component units they
        // expand to (a 16-set pack may legitimately put 800 sets in the cart).
        ensure_line_cap(parent_quantity, &bundle_details.title)?;

        for component in &bundle_details.components {
            if component.quantity <= 0 {
                return Err(Error::validation(
                    "Bundle component quantity must be positive",
                ));
            }
            let existing = items
                .iter()
                .find(|item| item.product_id == component.product_id && item.variant_id.is_none());
            if let Some(item) = existing {
                ensure_bundle_component(item, bundle_product_id)?;
            }
            let increment = component
                .quantity
                .checked_mul(quantity)
                .ok_or_else(|| Error::validation("Bundle component quantity is too large"))?;
            let requested = existing
                .map_or(0, |item| item.quantity)
                .checked_add(increment)
                .ok_or_else(|| Error::validation("Bundle component quantity is too large"))?;
            // Name what the customer ordered (the bundle), never the short
            // component: which component is low is itself a stock signal.
            ensure_stock(
                &mut tx,
                component.product_id,
                None,
                requested,
                1,
                &bundle_details.title,
            )
            .await?;
        }

        let parent_id = parent.map_or_else(Uuid::new_v4, |item| item.id);
        if let Some(item) = parent {
            update_quantity(&mut tx, item, parent_quantity).await?;
        } else {
            let mut item = CartItem {
                id: parent_id,
                cart_id,
                product_id: bundle_product_id,
                variant_id: None,
                quantity,
                unit_price: bundle_details.bundle_price,
                original_price: bundle_details.original_price,
                subtotal: Decimal::ZERO,
                discount_amount: Decimal::ZERO,
                total: Decimal::ZERO,
                sku: bundle_details.sku,
                title: bundle_details.title,
                variant_title: Some("Bundle".to_string()),
                image_url: bundle_details.image_url,
                requires_shipping: bundle_details.requires_shipping,
                is_gift_card: false,
                custom_attributes: Some(serde_json::json!({
                    "is_bundle_parent": true,
                    "bundle_product_id": bundle_product_id.to_string(),
                })),
                promotion_ids: Vec::new(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            item.calculate_totals();
            insert_item(&mut tx, &item).await?;
        }

        for component in &bundle_details.components {
            let existing = items
                .iter()
                .find(|item| item.product_id == component.product_id && item.variant_id.is_none());
            let increment = component.quantity * quantity;
            if let Some(item) = existing {
                let requested = item.quantity + increment;
                update_quantity(&mut tx, item, requested).await?;
            } else {
                let mut item = CartItem {
                    id: Uuid::new_v4(),
                    cart_id,
                    product_id: component.product_id,
                    variant_id: None,
                    quantity: increment,
                    unit_price: component.unit_price,
                    original_price: component.unit_price,
                    subtotal: Decimal::ZERO,
                    discount_amount: Decimal::ZERO,
                    total: Decimal::ZERO,
                    sku: component.sku.clone(),
                    title: component.title.clone(),
                    variant_title: Some(format!("Bundle Component ({}x)", component.quantity)),
                    image_url: component.image_url.clone(),
                    requires_shipping: component.requires_shipping,
                    is_gift_card: false,
                    custom_attributes: Some(serde_json::json!({
                        "bundle_parent_id": bundle_product_id.to_string(),
                        "is_bundle_component": true,
                    })),
                    promotion_ids: Vec::new(),
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                };
                item.calculate_totals();
                insert_item(&mut tx, &item).await?;
            }
        }

        self.recalculate_tx(&mut tx, cart_id).await?;
        let mut stored: Vec<_> = lock_items(&mut tx, cart_id)
            .await?
            .into_iter()
            .filter(|item| {
                item.id == parent_id
                    || (is_bundle_component(item)
                        && bundle_component_parent_id(item).ok() == Some(bundle_product_id))
            })
            .collect();
        tx.commit().await?;
        stored.sort_by_key(|item| (item.id != parent_id, item.created_at));
        Ok(stored)
    }

    pub(crate) async fn update_item(
        &self,
        cart_id: Uuid,
        item_id: Uuid,
        input: UpdateCartItemInput,
    ) -> Result<CartItem> {
        if input.quantity < 0 {
            return Err(Error::validation("Quantity cannot be negative"));
        }

        let mut tx = self.db.pool().begin().await?;
        lock_cart(&mut tx, cart_id).await?;
        let items = lock_items(&mut tx, cart_id).await?;
        let item = items
            .iter()
            .find(|item| item.id == item_id)
            .ok_or_else(|| Error::not_found("Cart item not found"))?;
        let original = item.clone();

        if is_bundle_component(item) {
            return Err(Error::validation(
                "Bundle components must be updated through their parent item",
            ));
        }
        if gift_promotion(item).is_some() {
            return Err(Error::validation(
                "A gift line follows its promotion and cannot be changed",
            ));
        }

        if is_bundle_parent(item) {
            let parent_product_id = bundle_parent_product_id(item)?;
            let children: Vec<_> = items
                .iter()
                .filter(|child| {
                    is_bundle_component(child)
                        && bundle_component_parent_id(child).ok() == Some(parent_product_id)
                })
                .collect();

            if input.quantity == 0 {
                for child in children {
                    sqlx::query("DELETE FROM cart_items WHERE id = $1")
                        .bind(child.id)
                        .execute(&mut *tx)
                        .await?;
                }
            } else {
                if original.quantity <= 0 {
                    return Err(Error::internal("Bundle parent has an invalid quantity"));
                }
                ensure_line_cap(input.quantity, &item.title)?;
                for child in children {
                    if child.quantity % original.quantity != 0 {
                        return Err(Error::internal("Bundle component quantity is inconsistent"));
                    }
                    let multiplier = child.quantity / original.quantity;
                    let requested = multiplier.checked_mul(input.quantity).ok_or_else(|| {
                        Error::validation("Bundle component quantity is too large")
                    })?;
                    // Bundle components reserve stock in units of the component
                    // product; pack multipliers apply to standalone lines only.
                    // The refusal names the bundle the customer is updating.
                    ensure_stock(
                        &mut tx,
                        child.product_id,
                        child.variant_id,
                        requested,
                        1,
                        &item.title,
                    )
                    .await?;
                }
                for child in items.iter().filter(|child| {
                    is_bundle_component(child)
                        && bundle_component_parent_id(child).ok() == Some(parent_product_id)
                }) {
                    let multiplier = child.quantity / original.quantity;
                    update_quantity(&mut tx, child, multiplier * input.quantity).await?;
                }
            }
        } else if input.quantity > 0 {
            // Regular line: quantity counts packs; convert inside this same
            // locked transaction using the CURRENT stored pack size.
            ensure_line_cap(input.quantity, &item.title)?;
            let pack_size = line_pack_size(&mut tx, item.product_id, item.variant_id).await?;
            ensure_stock(
                &mut tx,
                item.product_id,
                item.variant_id,
                input.quantity,
                pack_size,
                &item.title,
            )
            .await?;
        }

        if input.quantity == 0 {
            sqlx::query("DELETE FROM cart_items WHERE id = $1")
                .bind(item_id)
                .execute(&mut *tx)
                .await?;
        } else {
            update_quantity(&mut tx, item, input.quantity).await?;
        }

        self.recalculate_tx(&mut tx, cart_id).await?;
        let stored = if input.quantity == 0 {
            original
        } else {
            find_item_by_id(&mut tx, item_id)
                .await?
                .ok_or_else(|| Error::not_found("Cart item not found"))?
        };
        tx.commit().await?;
        Ok(stored)
    }

    /// Merge the guest cart's lines into the customer cart under the line cap.
    ///
    /// Matching lines (same product + variant) are combined and clamped to
    /// MAX_CART_LINE_QUANTITY, so repeated merges can never accumulate past
    /// the cap and no duplicate lines are created. Bundle parents merge as
    /// ordered packs; their component lines are regenerated from the merged
    /// parent quantity so parent and children stay consistent. Merge never
    /// reads stock — checkout gates that — and conflicts with existing bundle
    /// lines are refused exactly like the add path.
    pub(crate) async fn merge_items(&self, from_cart_id: Uuid, to_cart_id: Uuid) -> Result<()> {
        let mut tx = self.db.pool().begin().await?;
        // Lock both carts in a stable order so concurrent merges cannot deadlock.
        let (first, second) = if from_cart_id < to_cart_id {
            (from_cart_id, to_cart_id)
        } else {
            (to_cart_id, from_cart_id)
        };
        lock_cart(&mut tx, first).await?;
        lock_cart(&mut tx, second).await?;
        let guest_items = lock_items(&mut tx, from_cart_id).await?;
        let items = lock_items(&mut tx, to_cart_id).await?;

        for guest in &guest_items {
            if guest.quantity <= 0 {
                continue;
            }
            // Component lines are regenerated from their merged parent.
            if is_bundle_component(guest) {
                continue;
            }
            if is_bundle_parent(guest) {
                let bundle_id = bundle_parent_product_id(guest)?;
                let parent = items
                    .iter()
                    .find(|item| item.product_id == guest.product_id && item.variant_id.is_none());
                if let Some(item) = parent {
                    ensure_bundle_parent(item, bundle_id)?;
                    if item.quantity <= 0 {
                        return Err(Error::internal("Bundle parent has an invalid quantity"));
                    }
                }
                let merged = parent
                    .map_or(0, |item| item.quantity)
                    .checked_add(guest.quantity)
                    .ok_or_else(|| Error::validation("Quantity is too large"))?
                    .min(MAX_CART_LINE_QUANTITY);

                // Per-pack multipliers: the customer's existing children win;
                // components only the guest knows about use the guest's ratio.
                let mut multipliers: Vec<(Uuid, i32, &CartItem)> = Vec::new();
                for child in items.iter().filter(|child| {
                    is_bundle_component(child)
                        && bundle_component_parent_id(child).ok() == Some(bundle_id)
                }) {
                    let parent_quantity = parent.map_or(guest.quantity, |item| item.quantity);
                    if child.quantity % parent_quantity != 0 {
                        return Err(Error::internal("Bundle component quantity is inconsistent"));
                    }
                    multipliers.push((child.product_id, child.quantity / parent_quantity, child));
                }
                let guest_only: Vec<&CartItem> = guest_items
                    .iter()
                    .filter(|child| {
                        is_bundle_component(child)
                            && bundle_component_parent_id(child).ok() == Some(bundle_id)
                            && !multipliers.iter().any(|(id, _, _)| *id == child.product_id)
                    })
                    .collect();
                for child in guest_only {
                    if child.quantity % guest.quantity != 0 {
                        return Err(Error::internal("Bundle component quantity is inconsistent"));
                    }
                    multipliers.push((child.product_id, child.quantity / guest.quantity, child));
                }

                match parent {
                    Some(item) => {
                        update_quantity(&mut tx, item, merged).await?;
                    }
                    None => {
                        let mut item = guest.clone();
                        item.id = Uuid::new_v4();
                        item.cart_id = to_cart_id;
                        item.quantity = merged;
                        item.calculate_totals();
                        item.created_at = Utc::now();
                        item.updated_at = Utc::now();
                        insert_item(&mut tx, &item).await?;
                    }
                }

                for (product_id, multiplier, source) in multipliers {
                    let requested = multiplier.checked_mul(merged).ok_or_else(|| {
                        Error::validation("Bundle component quantity is too large")
                    })?;
                    let existing = items
                        .iter()
                        .find(|item| item.product_id == product_id && item.variant_id.is_none());
                    if let Some(item) = existing {
                        ensure_bundle_component(item, bundle_id)?;
                        update_quantity(&mut tx, item, requested).await?;
                    } else {
                        let mut item = source.clone();
                        item.id = Uuid::new_v4();
                        item.cart_id = to_cart_id;
                        item.quantity = requested;
                        item.calculate_totals();
                        item.created_at = Utc::now();
                        item.updated_at = Utc::now();
                        insert_item(&mut tx, &item).await?;
                    }
                }
            } else {
                let existing = items.iter().find(|item| {
                    item.product_id == guest.product_id && item.variant_id == guest.variant_id
                });
                if let Some(item) = existing {
                    ensure_regular(item)?;
                }
                let merged = existing
                    .map_or(0, |item| item.quantity)
                    .checked_add(guest.quantity)
                    .ok_or_else(|| Error::validation("Quantity is too large"))?
                    .min(MAX_CART_LINE_QUANTITY);
                if let Some(item) = existing {
                    update_quantity(&mut tx, item, merged).await?;
                } else {
                    let mut item = guest.clone();
                    item.id = Uuid::new_v4();
                    item.cart_id = to_cart_id;
                    item.quantity = merged;
                    item.calculate_totals();
                    item.created_at = Utc::now();
                    item.updated_at = Utc::now();
                    insert_item(&mut tx, &item).await?;
                }
            }
        }

        self.recalculate_tx(&mut tx, to_cart_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn remove_item(&self, cart_id: Uuid, item_id: Uuid) -> Result<()> {
        let mut tx = self.db.pool().begin().await?;
        lock_cart(&mut tx, cart_id).await?;
        let items = lock_items(&mut tx, cart_id).await?;
        let item = items
            .iter()
            .find(|item| item.id == item_id)
            .ok_or_else(|| Error::not_found("Cart item not found"))?;

        if is_bundle_component(item) {
            return Err(Error::validation(
                "Bundle components must be removed through their parent item",
            ));
        }
        if is_bundle_parent(item) {
            let parent_product_id = bundle_parent_product_id(item)?;
            for child in items.iter().filter(|child| {
                is_bundle_component(child)
                    && bundle_component_parent_id(child).ok() == Some(parent_product_id)
            }) {
                sqlx::query("DELETE FROM cart_items WHERE id = $1")
                    .bind(child.id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query("DELETE FROM cart_items WHERE id = $1")
            .bind(item_id)
            .execute(&mut *tx)
            .await?;
        self.recalculate_tx(&mut tx, cart_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn clear_cart(&self, cart_id: Uuid) -> Result<()> {
        let mut tx = self.db.pool().begin().await?;
        lock_cart(&mut tx, cart_id).await?;
        sqlx::query("DELETE FROM cart_items WHERE cart_id = $1")
            .bind(cart_id)
            .execute(&mut *tx)
            .await?;
        self.recalculate_tx(&mut tx, cart_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn recalculate_cart(&self, cart_id: Uuid) -> Result<()> {
        let mut tx = self.db.pool().begin().await?;
        lock_cart(&mut tx, cart_id).await?;
        self.recalculate_tx(&mut tx, cart_id).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn recalculate_tx(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        cart_id: Uuid,
    ) -> Result<()> {
        let cart = lock_cart(tx, cart_id).await?;
        let repriced = crate::services::price_list_service::reprice_cart_lines(
            &mut **tx,
            cart_id,
            cart.customer_id,
            cart.email.as_deref(),
        )
        .await?;
        let items = lock_items(tx, cart_id).await?;
        let outcome = evaluate_promotions(&repriced, &items);
        let items = if sync_gifts(tx, cart_id, &items, &outcome.gifts).await? {
            lock_items(tx, cart_id).await?
        } else {
            items
        };
        let subtotal: Decimal = items
            .iter()
            .filter(|item| !is_bundle_component(item))
            .map(|item| item.subtotal)
            .sum();
        let coupon = self.coupon_discount(&cart, subtotal, &items).await?;
        let room = subtotal - outcome.discount() - coupon;
        let (points, loyalty) = redeemable_points(tx, &cart, &repriced.context, room).await?;
        allocate_discounts(tx, &items, &outcome, coupon + loyalty).await?;
        let mut applied = outcome.applied.clone();
        if points > 0 {
            applied.push(CartPromotion {
                id: Uuid::nil(),
                name: format!("{points} points"),
                kind: "loyalty".into(),
                discount: loyalty,
                points: Some(points),
            });
        }
        let discount_total = outcome.discount() + coupon + loyalty;
        sqlx::query(
            "UPDATE carts SET subtotal = $2, discount_total = $3, tax_total = 0, total = $4, \
             promotions = $5, catalogue_promotions = $6, updated_at = NOW() WHERE id = $1",
        )
        .bind(cart_id)
        .bind(subtotal)
        .bind(discount_total)
        .bind(subtotal - discount_total + cart.shipping_total)
        .bind(sqlx::types::Json(&applied))
        .bind(sqlx::types::Json(&repriced.catalogue_savings))
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// What the cart's coupon takes off
    async fn coupon_discount(
        &self,
        cart: &Cart,
        subtotal: Decimal,
        items: &[CartItem],
    ) -> Result<Decimal> {
        let Some(code) = &cart.coupon_code else {
            return Ok(Decimal::ZERO);
        };
        match self.coupon_repo.find_by_code(code).await? {
            Some(coupon) => {
                self.coupon_service
                    .calculate_discount(&coupon, subtotal, items)
                    .await
            }
            None => Ok(Decimal::ZERO),
        }
    }
}

/// A line free under a gift promotion
fn gift_promotion(item: &CartItem) -> Option<Uuid> {
    item.custom_attributes
        .as_ref()?
        .get("gift_promotion_id")?
        .as_str()?
        .parse()
        .ok()
}

/// Cart promotions on the regular lines (not bundles, not gifts). They count
/// units, as prices and price rules do: a line of packs is its units at the
/// unit price.
fn evaluate_promotions(repriced: &RepricedCart, items: &[CartItem]) -> CartOutcome {
    let combinable: HashMap<Uuid, bool> = repriced
        .promotions
        .iter()
        .map(|p| (p.id, p.combinable))
        .collect();
    let lines: Vec<CartLineView> = items
        .iter()
        .filter(|i| !is_bundle_parent(i) && !is_bundle_component(i) && gift_promotion(i).is_none())
        .map(|i| {
            let pack = repriced.pack_sizes.get(&i.id).copied().unwrap_or(1).max(1);
            CartLineView {
                id: i.id,
                product_id: i.product_id,
                variant_id: i.variant_id,
                quantity: i.quantity.saturating_mul(pack),
                unit_price: i.unit_price / Decimal::from(pack),
                categories: repriced
                    .paths
                    .get(&i.product_id)
                    .cloned()
                    .unwrap_or_default(),
                promotions: i
                    .promotion_ids
                    .iter()
                    .map(|id| (*id, combinable.get(id).copied().unwrap_or(false)))
                    .collect(),
            }
        })
        .collect();
    evaluate_cart(&repriced.promotions, &lines)
}

/// Whether `stock` units hold `quantity` packs of `pack` units
fn gift_fits(stock: i64, quantity: i32, pack: i32) -> bool {
    stock >= i64::from(quantity) * i64::from(pack.max(1))
}

/// A free gift line for `promotion`: `quantity` packs of the product (single
/// units when it is not sold in packs), when it is on sale and they are in
/// stock
async fn gift_line(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: Uuid,
    promotion: Uuid,
    product: Uuid,
    quantity: i32,
) -> Result<Option<CartItem>> {
    let row: Option<(String, Option<String>, Decimal, i32, i64)> = sqlx::query_as(
        "SELECT p.title, p.sku, p.price, p.pack_size, \
           COALESCE((SELECT SUM(available_quantity) FROM inventory_levels l \
           WHERE l.product_id = p.id AND l.variant_id IS NULL), 0)::bigint \
         FROM products p WHERE p.id = $1 AND p.is_active",
    )
    .bind(product)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((title, sku, price, pack, _)) = row.filter(|r| gift_fits(r.4, quantity, r.3)) else {
        return Ok(None);
    };
    Ok(Some(CartItem {
        id: Uuid::new_v4(),
        cart_id,
        product_id: product,
        variant_id: None,
        quantity,
        unit_price: Decimal::ZERO,
        // per pack, as the line's other prices
        original_price: price * Decimal::from(pack.max(1)),
        subtotal: Decimal::ZERO,
        discount_amount: Decimal::ZERO,
        total: Decimal::ZERO,
        sku,
        title,
        variant_title: None,
        image_url: None,
        requires_shipping: true,
        is_gift_card: false,
        custom_attributes: Some(serde_json::json!({ "gift_promotion_id": promotion.to_string() })),
        promotion_ids: vec![promotion],
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }))
}

/// Make the cart's gift lines those the promotions give; whether any changed
async fn sync_gifts(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: Uuid,
    items: &[CartItem],
    gifts: &[(Uuid, Uuid, i32)],
) -> Result<bool> {
    let mut changed = false;
    for item in items {
        let wanted = gift_promotion(item).is_some_and(|p| {
            gifts
                .iter()
                .any(|g| *g == (p, item.product_id, item.quantity))
        });
        if gift_promotion(item).is_some() && !wanted {
            sqlx::query("DELETE FROM cart_items WHERE id = $1")
                .bind(item.id)
                .execute(&mut **tx)
                .await?;
            changed = true;
        }
    }
    for (promotion, product, quantity) in gifts {
        let present = items.iter().any(|i| {
            gift_promotion(i) == Some(*promotion)
                && i.product_id == *product
                && i.quantity == *quantity
        });
        if present {
            continue;
        }
        if let Some(line) = gift_line(tx, cart_id, *promotion, *product, *quantity).await? {
            insert_item(tx, &line).await?;
            changed = true;
        }
    }
    Ok(changed)
}

/// The loyalty points the cart redeems and what they take off (none for a
/// guest, outside the programme's audience, or below its minimum)
async fn redeemable_points(
    tx: &mut Transaction<'_, Postgres>,
    cart: &Cart,
    context: &crate::services::company_service::PricingContext,
    room: Decimal,
) -> Result<(i32, Decimal)> {
    let Some(customer) = cart.customer_id.filter(|_| cart.loyalty_points > 0) else {
        return Ok((0, Decimal::ZERO));
    };
    let settings = loyalty_service::settings(&mut **tx).await?;
    if !settings.reaches(context.pro) {
        return Ok((0, Decimal::ZERO));
    }
    let balance = loyalty_service::balance(&mut **tx, customer, &settings).await?;
    Ok(settings.redeemable(cart.loyalty_points, balance, room))
}

/// Each line's discount: its own promotion discount, plus its share of the
/// cart-wide discounts (coupon, points) by what it still costs
async fn allocate_discounts(
    tx: &mut Transaction<'_, Postgres>,
    items: &[CartItem],
    outcome: &CartOutcome,
    shared: Decimal,
) -> Result<()> {
    let own = |item: &CartItem| {
        outcome
            .line_discounts
            .get(&item.id)
            .copied()
            .unwrap_or_default()
    };
    let regular: Vec<&CartItem> = items.iter().filter(|i| !is_bundle_component(i)).collect();
    let base: Decimal = regular.iter().map(|i| i.subtotal - own(i)).sum();
    for item in regular {
        let ratio = if base > Decimal::ZERO {
            (item.subtotal - own(item)) / base
        } else {
            Decimal::ZERO
        };
        let discount = own(item) + (shared * ratio).round_dp(2);
        sqlx::query("UPDATE cart_items SET discount_amount = $2, total = $3, updated_at = NOW() WHERE id = $1")
            .bind(item.id)
            .bind(discount)
            .bind(item.subtotal - discount)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn lock_cart(tx: &mut Transaction<'_, Postgres>, cart_id: Uuid) -> Result<Cart> {
    let cart = sqlx::query_as::<_, Cart>("SELECT * FROM carts WHERE id = $1 FOR UPDATE")
        .bind(cart_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| Error::not_found("Cart not found"))?;
    if cart.converted_to_order {
        return Err(Error::validation(
            "Cart has already been converted to an order",
        ));
    }
    Ok(cart)
}

async fn lock_items(tx: &mut Transaction<'_, Postgres>, cart_id: Uuid) -> Result<Vec<CartItem>> {
    Ok(sqlx::query_as::<_, CartItem>(
        "SELECT * FROM cart_items WHERE cart_id = $1 ORDER BY created_at DESC FOR UPDATE",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?)
}

async fn find_item_by_id(
    tx: &mut Transaction<'_, Postgres>,
    item_id: Uuid,
) -> Result<Option<CartItem>> {
    Ok(
        sqlx::query_as::<_, CartItem>("SELECT * FROM cart_items WHERE id = $1")
            .bind(item_id)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

async fn insert_item(tx: &mut Transaction<'_, Postgres>, item: &CartItem) -> Result<CartItem> {
    Ok(sqlx::query_as::<_, CartItem>(
        r#"
        INSERT INTO cart_items (
            id, cart_id, product_id, variant_id, quantity, unit_price, original_price,
            subtotal, discount_amount, total, sku, title, variant_title, image_url,
            requires_shipping, is_gift_card, custom_attributes, created_at, updated_at
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)
        RETURNING *
        "#,
    )
    .bind(item.id)
    .bind(item.cart_id)
    .bind(item.product_id)
    .bind(item.variant_id)
    .bind(item.quantity)
    .bind(item.unit_price)
    .bind(item.original_price)
    .bind(item.subtotal)
    .bind(item.discount_amount)
    .bind(item.total)
    .bind(&item.sku)
    .bind(&item.title)
    .bind(&item.variant_title)
    .bind(&item.image_url)
    .bind(item.requires_shipping)
    .bind(item.is_gift_card)
    .bind(&item.custom_attributes)
    .bind(item.created_at)
    .bind(item.updated_at)
    .fetch_one(&mut **tx)
    .await?)
}

async fn update_quantity(
    tx: &mut Transaction<'_, Postgres>,
    item: &CartItem,
    quantity: i32,
) -> Result<CartItem> {
    let subtotal = item.unit_price * Decimal::from(quantity);
    let total = subtotal - item.discount_amount;
    Ok(sqlx::query_as::<_, CartItem>(
        "UPDATE cart_items SET quantity = $2, subtotal = $3, total = $4, updated_at = NOW() WHERE id = $1 RETURNING *",
    )
    .bind(item.id)
    .bind(quantity)
    .bind(subtotal)
    .bind(total)
    .fetch_one(&mut **tx)
    .await?)
}

/// The per-line order cap, checked before any stock lookup so the
/// accept/refuse boundary is a fixed policy number, never the on-hand level.
/// `quantity` is what the customer orders (packs / bundles), not the units a
/// bundle expands to. The message carries the policy number only — no stock.
fn ensure_line_cap(quantity: i32, title: &str) -> Result<()> {
    if quantity > MAX_CART_LINE_QUANTITY {
        return Err(Error::validation(cart_line_cap_message(title)));
    }
    Ok(())
}

async fn ensure_stock(
    tx: &mut Transaction<'_, Postgres>,
    product_id: Uuid,
    variant_id: Option<Uuid>,
    requested: i32,
    pack_size: i32,
    title: &str,
) -> Result<()> {
    // Pack -> unit conversion happens HERE, inside the locked cart transaction
    // that also reads stock and mutates the cart — never as a separate
    // read-then-write. Checked i64 arithmetic refuses overflow.
    let requested_units = i64::from(requested)
        .checked_mul(i64::from(pack_size))
        .ok_or_else(|| Error::validation("Quantity is too large"))?;
    let available: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(available_quantity), 0) FROM inventory_levels WHERE product_id = $1 AND variant_id IS NOT DISTINCT FROM $2",
    )
    .bind(product_id)
    .bind(variant_id)
    .fetch_one(&mut **tx)
    .await?;
    if requested_units > available {
        // Exact counts are internal: no on-hand number in customer errors.
        return Err(Error::validation(format!(
            "Not enough stock for '{}'",
            title
        )));
    }
    Ok(())
}

/// Effective pack size for a cart line, read inside the caller's transaction:
/// the variant's pack_size when set, otherwise the product's (NULL inherits).
async fn line_pack_size(
    tx: &mut Transaction<'_, Postgres>,
    product_id: Uuid,
    variant_id: Option<Uuid>,
) -> Result<i32> {
    let product_pack: i32 = sqlx::query_scalar("SELECT pack_size FROM products WHERE id = $1")
        .bind(product_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| Error::not_found("Product not found"))?;
    match variant_id {
        None => Ok(product_pack),
        Some(vid) => {
            let variant_pack: Option<i32> = sqlx::query_scalar(
                "SELECT pack_size FROM product_variants WHERE id = $1 AND product_id = $2",
            )
            .bind(vid)
            .bind(product_id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| Error::not_found("Product variant not found"))?;
            Ok(variant_pack.unwrap_or(product_pack))
        }
    }
}

fn ensure_regular(item: &CartItem) -> Result<()> {
    if is_bundle_parent(item) || is_bundle_component(item) {
        return Err(Error::validation(
            "This product already belongs to a bundle in the cart",
        ));
    }
    Ok(())
}

fn ensure_bundle_parent(item: &CartItem, bundle_product_id: Uuid) -> Result<()> {
    if !is_bundle_parent(item) || bundle_parent_product_id(item)? != bundle_product_id {
        return Err(Error::validation(
            "The bundle conflicts with an existing cart item",
        ));
    }
    Ok(())
}

fn ensure_bundle_component(item: &CartItem, bundle_product_id: Uuid) -> Result<()> {
    if !is_bundle_component(item) || bundle_component_parent_id(item)? != bundle_product_id {
        return Err(Error::validation(
            "A bundle component conflicts with an existing cart item",
        ));
    }
    Ok(())
}

fn is_bundle_parent(item: &CartItem) -> bool {
    item.custom_attributes
        .as_ref()
        .and_then(|attributes| attributes.get("is_bundle_parent"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn is_bundle_component(item: &CartItem) -> bool {
    item.custom_attributes
        .as_ref()
        .and_then(|attributes| attributes.get("is_bundle_component"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn bundle_parent_product_id(item: &CartItem) -> Result<Uuid> {
    item.custom_attributes
        .as_ref()
        .and_then(|attributes| attributes.get("bundle_product_id"))
        .and_then(|value| value.as_str())
        .ok_or_else(|| Error::internal("Bundle parent metadata is missing"))?
        .parse()
        .map_err(|_| Error::internal("Bundle parent metadata is invalid"))
}

fn bundle_component_parent_id(item: &CartItem) -> Result<Uuid> {
    item.custom_attributes
        .as_ref()
        .and_then(|attributes| attributes.get("bundle_parent_id"))
        .and_then(|value| value.as_str())
        .ok_or_else(|| Error::internal("Bundle component metadata is missing"))?
        .parse()
        .map_err(|_| Error::internal("Bundle component metadata is invalid"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::promotion_service::Promotion;
    use rust_decimal_macros::dec;

    fn buy_three_get_one() -> Promotion {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "name": "3+1", "kind": "buy_x_get_y", "audience": "both",
            "scope": "all", "target_id": null, "value": null, "buy_quantity": 3, "get_quantity": 1,
            "tiers": null, "min_amount": null, "min_quantity": null, "first_order_only": false,
            "max_uses": null, "max_uses_per_customer": null, "combinable": false,
            "gift_product_id": null, "gift_quantity": 1, "starts_at": null, "ends_at": null,
            "is_active": true, "created_at": Utc::now(), "updated_at": Utc::now()
        }))
        .unwrap()
    }

    fn line(quantity: i32, unit_price: Decimal) -> CartItem {
        CartItem {
            id: Uuid::new_v4(),
            cart_id: Uuid::new_v4(),
            product_id: Uuid::new_v4(),
            variant_id: None,
            quantity,
            unit_price,
            original_price: unit_price,
            subtotal: unit_price * Decimal::from(quantity),
            discount_amount: Decimal::ZERO,
            total: unit_price * Decimal::from(quantity),
            sku: None,
            title: "Tiles".into(),
            variant_title: None,
            image_url: None,
            requires_shipping: true,
            is_gift_card: false,
            custom_attributes: None,
            promotion_ids: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn cart_promotions_count_the_units_of_a_pack_line() {
        // one pack of 6 at 12.00 (2.00 a unit): buy 3 get 1 frees one unit
        let pack = line(1, dec!(12.00));
        let repriced = RepricedCart {
            context: Default::default(),
            promotions: vec![buy_three_get_one()],
            paths: HashMap::new(),
            catalogue_savings: Vec::new(),
            pack_sizes: HashMap::from([(pack.id, 6)]),
        };
        assert_eq!(
            evaluate_promotions(&repriced, &[pack]).discount(),
            dec!(2.00)
        );
    }

    #[test]
    fn a_gift_needs_the_units_of_its_packs_in_stock() {
        assert!(gift_fits(12, 2, 6));
        assert!(!gift_fits(5, 1, 6));
        assert!(gift_fits(1, 1, 1));
    }
}
