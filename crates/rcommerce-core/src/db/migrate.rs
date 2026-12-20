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

//! Database migration system for R Commerce
//!
//! This module provides automatic database schema management:
//! - Runs migrations on startup
//! - Tracks applied migrations
//! - Supports seeding demo data
//!
//! MIGRATION SYSTEM NOTES:
//! - Migration 1 (001_complete_schema.sql) is a comprehensive, self-contained migration
//!   that creates the entire database schema in correct dependency order.
//! - This is the ONLY migration needed for fresh installations.
//! - All previous migrations (001-025) have been consolidated into this single file.
//! - The migration is idempotent - it drops everything first and recreates from scratch.

use sqlx::{PgPool, Row};
use tracing::{error, info, warn};

use crate::{Error, Result};

/// Migration record tracking applied migrations
#[derive(Debug, Clone)]
pub struct Migration {
    pub version: i64,
    pub name: String,
    pub applied_at: chrono::DateTime<chrono::Utc>,
}

/// Database migration manager
pub struct Migrator {
    pool: PgPool,
}

impl Migrator {
    /// Create a new migrator instance
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Initialize migration tracking table
    async fn init_migration_table(&self) -> Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS _migrations (
                version BIGINT PRIMARY KEY,
                name VARCHAR(255) NOT NULL,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .map_err(Error::Database)?;

        Ok(())
    }

    /// Get list of applied migrations
    async fn get_applied_migrations(&self) -> Result<Vec<Migration>> {
        let rows =
            sqlx::query(r#"SELECT version, name, applied_at FROM _migrations ORDER BY version"#)
                .fetch_all(&self.pool)
                .await
                .map_err(Error::Database)?;

        let migrations = rows
            .into_iter()
            .map(|row| Migration {
                version: row.get("version"),
                name: row.get("name"),
                applied_at: row.get("applied_at"),
            })
            .collect();

        Ok(migrations)
    }

    /// Record a migration as applied
    async fn record_migration(&self, version: i64, name: &str) -> Result<()> {
        sqlx::query(
            r#"INSERT INTO _migrations (version, name) VALUES ($1, $2) ON CONFLICT DO NOTHING"#,
        )
        .bind(version)
        .bind(name)
        .execute(&self.pool)
        .await
        .map_err(Error::Database)?;

        Ok(())
    }

    /// Run all pending migrations
    pub async fn migrate(&self) -> Result<()> {
        info!("Initializing migration system...");
        self.init_migration_table().await?;

        let applied = self.get_applied_migrations().await?;
        info!("Found {} applied migrations", applied.len());

        // Define all migrations
        // Note: Only migration 1 is needed - it's a comprehensive schema creation
        let migrations = vec![
            (
                1,
                "complete_schema",
                include_str!("../../migrations/001_complete_schema.sql"),
            ),
            (
                2,
                "tax_system",
                include_str!("../../migrations/002_tax_system.sql"),
            ),
            (
                3,
                "inventory_notifications_fulfillment",
                include_str!("../../migrations/003_inventory_notifications_fulfillment.sql"),
            ),
            (
                4,
                "add_customer_imported_flag",
                include_str!("../../migrations/004_add_customer_imported_flag.sql"),
            ),
            (
                5,
                "add_email_verified",
                include_str!("../../migrations/005_add_email_verified.sql"),
            ),
            (
                6,
                "fix_order_item_titles",
                include_str!("../../migrations/004_fix_order_item_titles.sql"),
            ),
            (
                7,
                "notification_delivery_and_tracking_tables",
                include_str!("../../migrations/007_notification_delivery_and_tracking_tables.sql"),
            ),
            (
                8,
                "product_reviews_and_newsletter",
                include_str!("../../migrations/008_product_reviews_and_newsletter.sql"),
            ),
            (
                9,
                "rename_orders_email",
                include_str!("../../migrations/009_rename_orders_email.sql"),
            ),
            (
                10,
                "align_currency_columns",
                include_str!("../../migrations/010_align_currency_columns.sql"),
            ),
            (
                11,
                "widen_api_key_prefix",
                include_str!("../../migrations/011_widen_api_key_prefix.sql"),
            ),
            (
                12,
                "accounting_export",
                include_str!("../../migrations/012_accounting_export.sql"),
            ),
            (
                13,
                "stock_reservations_order_id_nullable",
                include_str!("../../migrations/013_stock_reservations_order_id_nullable.sql"),
            ),
            (
                14,
                "inventory_levels_dedupe",
                include_str!("../../migrations/014_inventory_levels_dedupe.sql"),
            ),
            (
                15,
                "stock_movement_type_enum",
                include_str!("../../migrations/015_stock_movement_type_enum.sql"),
            ),
            (
                16,
                "fresh_install_drift_fix",
                include_str!("../../migrations/016_fresh_install_drift_fix.sql"),
            ),
            (
                17,
                "product_gtin",
                include_str!("../../migrations/017_product_gtin.sql"),
            ),
            (
                18,
                "product_variant_gtin",
                include_str!("../../migrations/018_product_variant_gtin.sql"),
            ),
            (
                19,
                "payments_legacy",
                include_str!("../../migrations/019_payments_legacy.sql"),
            ),
            (
                20,
                "subscriptions_money",
                include_str!("../../migrations/020_subscriptions_money.sql"),
            ),
            (
                21,
                "default_warehouse",
                include_str!("../../migrations/021_default_warehouse.sql"),
            ),
            (
                22,
                "saved_payment_method_ownership",
                include_str!("../../migrations/022_saved_payment_method_ownership.sql"),
            ),
            (
                23,
                "subscription_order_unique",
                include_str!("../../migrations/023_subscription_order_unique.sql"),
            ),
            (
                25,
                "catalog_translations",
                include_str!("../../migrations/025_catalog_translations.sql"),
            ),
            (
                26,
                "store_locations",
                include_str!("../../migrations/026_store_locations.sql"),
            ),
            (
                24,
                "catalogue_sync",
                include_str!("../../migrations/024_catalogue_sync.sql"),
            ),
            (
                27,
                "staff_roles",
                include_str!("../../migrations/027_staff_roles.sql"),
            ),
            (
                28,
                "stock_movement_actor",
                include_str!("../../migrations/028_stock_movement_actor.sql"),
            ),
            (
                29,
                "auth_sessions",
                include_str!("../../migrations/029_auth_sessions.sql"),
            ),
            (
                30,
                "catalog_search_text",
                include_str!("../../migrations/030_catalog_search_text.sql"),
            ),
            (
                31,
                "customer_locale",
                include_str!("../../migrations/031_customer_locale.sql"),
            ),
            (
                32,
                "companies",
                include_str!("../../migrations/032_companies.sql"),
            ),
            (
                33,
                "price_lists",
                include_str!("../../migrations/033_price_lists.sql"),
            ),
            (
                34,
                "invoices",
                include_str!("../../migrations/034_invoices.sql"),
            ),
            (
                35,
                "search_languages",
                include_str!("../../migrations/035_search_languages.sql"),
            ),
            (
                36,
                "promotions_loyalty",
                include_str!("../../migrations/036_promotions_loyalty.sql"),
            ),
            (
                37,
                "content_blocks",
                include_str!("../../migrations/037_content_blocks.sql"),
            ),
            (
                38,
                "order_events_loyalty_card",
                include_str!("../../migrations/038_order_events_loyalty_card.sql"),
            ),
            (
                39,
                "pricing_history",
                include_str!("../../migrations/039_pricing_history.sql"),
            ),
            (
                40,
                "promotion_kinds_display",
                include_str!("../../migrations/040_promotion_kinds_display.sql"),
            ),
            (
                41,
                "order_company",
                include_str!("../../migrations/041_order_company.sql"),
            ),
            (
                42,
                "staff_layouts",
                include_str!("../../migrations/042_staff_layouts.sql"),
            ),
            (
                43,
                "point_of_sale",
                include_str!("../../migrations/043_point_of_sale.sql"),
            ),
            (
                44,
                "returns_credit_notes",
                include_str!("../../migrations/044_returns_credit_notes.sql"),
            ),
            (
                45,
                "company_logos",
                include_str!("../../migrations/045_company_logos.sql"),
            ),
            (
                46,
                "search_and_checkout_indexes",
                include_str!("../../migrations/046_search_and_checkout_indexes.sql"),
            ),
            (
                47,
                "cart_activity_index",
                include_str!("../../migrations/047_cart_activity_index.sql"),
            ),
            (
                48,
                "two_factor",
                include_str!("../../migrations/048_two_factor.sql"),
            ),
            (
                49,
                "stock_alerts",
                include_str!("../../migrations/049_stock_alerts.sql"),
            ),
            (
                50,
                "marketing_consents",
                include_str!("../../migrations/050_marketing_consents.sql"),
            ),
            (
                51,
                "cart_reminders",
                include_str!("../../migrations/051_cart_reminders.sql"),
            ),
            (
                52,
                "push_devices",
                include_str!("../../migrations/052_push_devices.sql"),
            ),
            (
                53,
                "order_items_product_index",
                include_str!("../../migrations/053_order_items_product_index.sql"),
            ),
            (
                54,
                "shop_order_recipients",
                include_str!("../../migrations/054_shop_order_recipients.sql"),
            ),
            (
                55,
                "articles_and_media",
                include_str!("../../migrations/055_articles_and_media.sql"),
            ),
            (
                56,
                "product_links",
                include_str!("../../migrations/056_product_links.sql"),
            ),
            (
                57,
                "transfers_and_counts",
                include_str!("../../migrations/057_transfers_and_counts.sql"),
            ),
            (
                58,
                "sign_in_attempts",
                include_str!("../../migrations/058_sign_in_attempts.sql"),
            ),
            (
                59,
                "sku_lookup_indexes",
                include_str!("../../migrations/059_sku_lookup_indexes.sql"),
            ),
            (
                60,
                "pack_size",
                include_str!("../../migrations/060_pack_size.sql"),
            ),
            (
                61,
                "reservation_fulfilled_status",
                include_str!("../../migrations/061_reservation_fulfilled_status.sql"),
            ),
            (
                62,
                "verified_buyer_reviews",
                include_str!("../../migrations/062_verified_buyer_reviews.sql"),
            ),
            (
                63,
                "auth_session_indexes",
                include_str!("../../migrations/063_auth_session_indexes.sql"),
            ),
            (
                64,
                "inventory_levels_nullsafe_unique",
                include_str!("../../migrations/064_inventory_levels_nullsafe_unique.sql"),
            ),
            (
                65,
                "enum_labels",
                include_str!("../../migrations/065_enum_labels.sql"),
            ),
            (
                66,
                "admin_audit_log",
                include_str!("../../migrations/066_admin_audit_log.sql"),
            ),
            (
                67,
                "admin_sessions",
                include_str!("../../migrations/067_admin_sessions.sql"),
            ),
            (
                68,
                "admin_two_factor",
                include_str!("../../migrations/068_admin_two_factor.sql"),
            ),
        ];

        for (version, name, sql) in migrations {
            if applied.iter().any(|m| m.version == version) {
                info!("Migration {} ({}) already applied, skipping", version, name);
                continue;
            }

            info!("Applying migration {} ({})...", version, name);

            // Execute the entire migration SQL as a single batch
            // This is necessary because splitting by semicolons breaks DO blocks
            sqlx::raw_sql(sql).execute(&self.pool).await.map_err(|e| {
                error!("Failed to execute migration {}: {}", version, e);
                Error::Database(e)
            })?;

            // Record migration
            self.record_migration(version, name).await?;
            info!("Migration {} ({}) applied successfully", version, name);
        }

        info!("All migrations completed successfully!");
        Ok(())
    }

    /// Reset database (drop all tables and re-run migrations)
    pub async fn reset(&self) -> Result<()> {
        warn!("RESETTING DATABASE - This will delete all data!");

        // Drop all tables
        sqlx::query(
            r#"
            DO $$ DECLARE
                r RECORD;
            BEGIN
                FOR r IN (SELECT tablename FROM pg_tables WHERE schemaname = 'public') LOOP
                    EXECUTE 'DROP TABLE IF EXISTS ' || quote_ident(r.tablename) || ' CASCADE';
                END LOOP;
            END $$;
            "#,
        )
        .execute(&self.pool)
        .await
        .map_err(Error::Database)?;

        // Drop all types
        sqlx::query(
            r#"
            DO $$ DECLARE
                r RECORD;
            BEGIN
                FOR r IN (SELECT typname FROM pg_type WHERE typtype = 'e' AND typnamespace = 'public'::regnamespace) LOOP
                    EXECUTE 'DROP TYPE IF EXISTS ' || quote_ident(r.typname) || ' CASCADE';
                END LOOP;
            END $$;
            "#
        )
        .execute(&self.pool)
        .await
        .map_err(Error::Database)?;

        info!("Database reset complete. Re-running migrations...");
        self.migrate().await?;

        Ok(())
    }

    /// Seed database with demo data
    pub async fn seed(&self) -> Result<()> {
        info!("Seeding database with demo data...");

        // Check if products already exist
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM products")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);

        if count > 0 {
            warn!(
                "Database already contains {} products, skipping seed",
                count
            );
            return Ok(());
        }

        // Insert demo products
        sqlx::query(
            r#"
            INSERT INTO products (
                id, title, slug, description, sku, price, compare_at_price, cost_price,
                currency, inventory_quantity, inventory_policy, product_type, inventory_management,
                weight, weight_unit, requires_shipping, is_active, is_featured,
                seo_title, seo_description, created_at, updated_at, published_at
            ) VALUES 
            (
                '550e8400-e29b-41d4-a716-446655440001',
                'Premium Wireless Headphones',
                'premium-wireless-headphones',
                'High-quality wireless headphones with active noise cancellation and 30-hour battery life.',
                'HEADPHONES-001', 299.99, 349.99, 150.00, 'USD', 100, 'deny', 'simple', true,
                0.25, 'kg', true, true, true,
                'Premium Wireless Headphones - 30hr Battery | R Commerce',
                'Experience premium sound with our wireless headphones.',
                NOW(), NOW(), NOW()
            ),
            (
                '550e8400-e29b-41d4-a716-446655440002',
                'Smart Watch Pro',
                'smart-watch-pro',
                'Advanced fitness tracking smartwatch with heart rate monitoring and GPS.',
                'WATCH-001', 399.99, 449.99, 200.00, 'USD', 75, 'deny', 'simple', true,
                0.05, 'kg', true, true, true,
                'Smart Watch Pro - Fitness & Health Tracking | R Commerce',
                'Track your fitness and health with Smart Watch Pro.',
                NOW(), NOW(), NOW()
            ),
            (
                '550e8400-e29b-41d4-a716-446655440003',
                'Portable Bluetooth Speaker',
                'portable-bluetooth-speaker',
                '360-degree immersive sound in a compact, portable design.',
                'SPEAKER-001', 149.99, 179.99, 75.00, 'USD', 150, 'deny', 'simple', true,
                0.5, 'kg', true, true, false,
                'Portable Bluetooth Speaker - 360 Sound | R Commerce',
                'Take your music anywhere with our portable Bluetooth speaker.',
                NOW(), NOW(), NOW()
            )
            "#
        )
        .execute(&self.pool)
        .await
        .map_err(Error::Database)?;

        // Insert product images
        sqlx::query(
            r#"
            INSERT INTO product_images (id, product_id, position, src, alt_text, created_at) VALUES
            ('550e8400-e29b-41d4-a716-446655441001', '550e8400-e29b-41d4-a716-446655440001', 1, '/uploads/products/headphones-main.jpg', 'Premium Wireless Headphones - Main View', NOW()),
            ('550e8400-e29b-41d4-a716-446655441002', '550e8400-e29b-41d4-a716-446655440002', 1, '/uploads/products/watch-main.jpg', 'Smart Watch Pro - Main View', NOW()),
            ('550e8400-e29b-41d4-a716-446655441003', '550e8400-e29b-41d4-a716-446655440003', 1, '/uploads/products/speaker-main.jpg', 'Portable Bluetooth Speaker - Main View', NOW())
            "#
        )
        .execute(&self.pool)
        .await
        .map_err(Error::Database)?;

        // Insert product variants
        sqlx::query(
            r#"
            INSERT INTO product_variants (
                id, product_id, title, sku, price, compare_at_price, cost_price,
                currency, inventory_quantity, inventory_policy, is_active, created_at, updated_at
            ) VALUES
            ('550e8400-e29b-41d4-a716-446655442001', '550e8400-e29b-41d4-a716-446655440001', 'Default', 'HEADPHONES-001-DEFAULT', 299.99, 349.99, 150.00, 'USD', 100, 'deny', true, NOW(), NOW()),
            ('550e8400-e29b-41d4-a716-446655442002', '550e8400-e29b-41d4-a716-446655440002', 'Default', 'WATCH-001-DEFAULT', 399.99, 449.99, 200.00, 'USD', 75, 'deny', true, NOW(), NOW()),
            ('550e8400-e29b-41d4-a716-446655442003', '550e8400-e29b-41d4-a716-446655440003', 'Default', 'SPEAKER-001-DEFAULT', 149.99, 179.99, 75.00, 'USD', 150, 'deny', true, NOW(), NOW())
            "#
        )
        .execute(&self.pool)
        .await
        .map_err(Error::Database)?;

        info!("Demo data seeded successfully!");
        Ok(())
    }

    /// Get database status
    pub async fn status(&self) -> Result<DbStatus> {
        self.init_migration_table().await?;

        let applied = self.get_applied_migrations().await?;

        // Get table counts
        let product_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM products")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);

        let customer_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM customers")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);

        let order_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);

        Ok(DbStatus {
            applied_migrations: applied.len() as i64,
            product_count,
            customer_count,
            order_count,
        })
    }
}

/// Database status information
#[derive(Debug, Clone)]
pub struct DbStatus {
    pub applied_migrations: i64,
    pub product_count: i64,
    pub customer_count: i64,
    pub order_count: i64,
}

/// Run migrations automatically on server start
pub async fn auto_migrate(pool: &PgPool) -> Result<()> {
    let migrator = Migrator::new(pool.clone());
    migrator.migrate().await?;
    Ok(())
}

/// Ensure the test schema exists, running the migrations at most once per
/// database per process.
///
/// Tests used to call `Migrator::migrate()` in every setup, which made many
/// tests issue DDL concurrently. DDL takes `AccessExclusiveLock`s that can
/// deadlock against the `RowExclusiveLock`s of tests already inserting data
/// (observed as 40P01 on PostgreSQL 16). This helper serializes the first
/// migration run per database name; later calls are no-ops, so after the
/// first setup no test performs DDL at all.
pub async fn ensure_test_migrations(pool: &PgPool) -> Result<()> {
    static DONE: std::sync::OnceLock<tokio::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let done = DONE.get_or_init(|| tokio::sync::Mutex::new(std::collections::HashSet::new()));

    // Serialize so concurrent first-time setups can't run DDL in parallel.
    let mut done = done.lock().await;
    let key = pool
        .connect_options()
        .get_database()
        .map(|d| d.to_string())
        .unwrap_or_default();
    if done.contains(&key) {
        return Ok(());
    }
    Migrator::new(pool.clone()).migrate().await?;
    // Some pre-existing test databases recorded migration 13 before the
    // schema fix stuck; re-apply it once so stock_reservations matches the
    // code. On healthy databases this is a no-op-ish drop/recreate of two
    // indexes.
    let fixup = include_str!("../../migrations/013_stock_reservations_order_id_nullable.sql");
    sqlx::raw_sql(fixup).execute(pool).await?;
    done.insert(key);
    Ok(())
}

/// Called by a DB-backed test that found no usable database.
///
/// Locally this prints the reason and returns, so the test skips and
/// `cargo test` passes on machines without PostgreSQL. In CI (the `CI`
/// environment variable is set, as GitHub Actions does) a missing database
/// would silently turn the whole suite into a no-op, so this panics instead
/// and the test fails loudly.
pub fn skip_db_test(reason: impl std::fmt::Display) {
    if std::env::var_os("CI").is_some() {
        panic!("TEST_DATABASE_URL required in CI; refusing to skip DB test: {reason}");
    }
    eprintln!("Skipping DB test: {reason}");
}
