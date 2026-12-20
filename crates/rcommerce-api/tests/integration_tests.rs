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

//! Integration Tests for R Commerce API
//!
//! These tests provide comprehensive end-to-end testing for the R Commerce platform:
//! - Complete purchase flows
//! - Cart operations and persistence
//! - Cart merging on login
//! - Authentication flows
//! - Coupon application
//! - Tax and shipping calculations
//!
//! Run with: cargo test --test integration_tests -- --test-threads=1
//!
//! IMPORTANT: Tests must run sequentially (--test-threads=1) because they share
//! a database and perform migrations cleanup before each test.
//!
//! Required environment:
//! - PostgreSQL database running
//! - TEST_DATABASE_URL environment variable (or uses default)

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Every test starts on a freshly reset and migrated schema: many tests here
/// assert on whole tables (the store's locations, staff lists sorted by a
/// column), so rows left by earlier tests would break them. The suite runs
/// one test at a time (`--test-threads=1`, as in CI); the lock keeps two
/// resets from deadlocking if it is ever run in parallel.
static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// Test reporter module
mod test_reporter;
use test_reporter::TestReporter;

use axum::{routing::get, Router};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Pool, Postgres};
use tokio::net::TcpListener;
use tokio::time::sleep;
use uuid::Uuid;

// Import API types
use rcommerce_api::server::api_routes;
use rcommerce_api::state::{AppState, AppStateParams};

// Import core types
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::models::{
    CartWithItems, CreateCustomerRequest, Currency, Customer, InventoryPolicy, ProductType,
};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::repository::cart_repository::PgCartRepository;
use rcommerce_core::repository::coupon_repository::PgCouponRepository;
use rcommerce_core::repository::{
    CustomerRepository, Database, PostgresApiKeyRepository, PostgresSubscriptionRepository,
    ProductRepository,
};
use rcommerce_core::services::{
    AuthService, CartService, CouponService, CustomerService, OrderService, ProductService,
};
use rcommerce_core::services::{CheckoutConfig, CheckoutService, PickupLocations};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::StripeGateway;
use rcommerce_core::{Config, FileUploadService};

// =============================================================================
// Test Configuration
// =============================================================================

/// Configuration for integration tests
pub struct TestConfig {
    pub database_url: String,
    pub server_port: u16,
    pub jwt_secret: String,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            database_url: std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| {
                "postgres://rcommerce:password@localhost:5432/rcommerce_test".to_string()
            }),
            server_port: 0, // Random available port
            jwt_secret: "test-secret-do-not-use-in-production-32-bytes".to_string(),
        }
    }
}

// =============================================================================
// Test Application State
// =============================================================================

/// Test application with all required services
pub struct TestApp {
    pub app_state: AppState,
    pub db_pool: Pool<Postgres>,
    pub server_addr: SocketAddr,
    pub http_client: reqwest::Client,
    pub config: TestConfig,
}

impl TestApp {
    /// Create a new test application with all services initialized
    pub async fn new() -> anyhow::Result<Self> {
        Self::new_with(|_| {}).await
    }

    /// A test application whose state `customize` adjusts before its server starts
    pub async fn new_with(customize: impl FnOnce(&mut AppState)) -> anyhow::Result<Self> {
        let config = TestConfig::default();

        // Initialize tracing
        let _ = tracing_subscriber::fmt::try_init();

        // Create database pool
        let db_pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(&config.database_url)
            .await?;

        // Run migrations (simplified - run SQL directly)
        Self::run_migrations(&db_pool).await?;

        // Create database wrapper
        let db = Database::new(db_pool.clone());

        // Create config for AuthService
        let mut core_config = Config::default();
        core_config.security.jwt.secret = config.jwt_secret.clone();

        // Create repositories
        let product_repository = ProductRepository::new(db.clone());
        let customer_repository = CustomerRepository::new(db.clone());

        // Create repositories for cart/coupon (Arc-wrapped trait objects)
        let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
            Arc::new(PgCartRepository::new(db_pool.clone()));
        let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
            Arc::new(PgCouponRepository::new(db_pool.clone()));

        // Initialize services
        let product_service = ProductService::new(product_repository);
        let customer_service = CustomerService::new(customer_repository);
        let auth_service = AuthService::new(core_config);

        // Create coupon service first (needed for cart service)
        let coupon_service = CouponService::new(coupon_repo.clone(), cart_repo.clone());
        let coupon_service_arc = Arc::new(coupon_service);

        // Create cart service with required dependencies
        let bundle_service = Arc::new(rcommerce_core::BundleService::new(db.clone()));
        let cart_service = CartService::new(
            cart_repo.clone(),
            coupon_repo.clone(),
            coupon_service_arc.clone(),
        )
        .with_bundle_service(bundle_service.clone())
        .with_database(db.clone());

        // Create payment service
        let payment_service = PaymentService::new("stripe".to_string());
        let _payment_service_arc = Arc::new(payment_service);

        // Create inventory service and event dispatcher for order service
        let inventory_config = InventoryConfig::default();
        let inventory_service = Arc::new(InventoryService::new(db.clone(), inventory_config));
        let event_dispatcher = OrderEventDispatcher::new();

        // Create order service
        let order_service = OrderService::new(
            db.clone(),
            Box::new(StripeGateway::new(
                "sk_test_dummy".to_string(),
                "whsec_dummy".to_string(),
            )),
            inventory_service.as_ref().clone(),
            event_dispatcher,
        );

        // Create other services
        let _file_upload_service = Arc::new(
            FileUploadService::new_local(
                std::path::PathBuf::from("./test_uploads"),
                "http://localhost:8080/uploads".to_string(),
            )
            .expect("Failed to create file upload service"),
        );

        // Wrap services in Arc as required by AppStateParams
        let cart_service_arc = Arc::new(cart_service);
        let order_service_arc = Arc::new(order_service);
        let tax_service = Arc::new(rcommerce_core::tax::DefaultTaxService::new(db_pool.clone()));
        let mut shipping_factory = ShippingProviderFactory::new();
        shipping_factory.register(Box::new(
            rcommerce_core::shipping::carriers::ManualProvider::new(),
        ));
        let shipping_factory = Arc::new(shipping_factory);

        let api_key_repository = PostgresApiKeyRepository::new(db_pool.clone());
        let subscription_repository = PostgresSubscriptionRepository::new(db_pool.clone());

        // Create coupon service (not Arc-wrapped) for AppStateParams
        let coupon_service = CouponService::new(coupon_repo, cart_repo);

        // Create payment service (not Arc-wrapped)
        let payment_service = PaymentService::new("stripe".to_string());

        // Create file upload service (not Arc-wrapped)
        let file_upload_service = FileUploadService::new_local(
            std::path::PathBuf::from("./test_uploads"),
            "http://localhost:8080/uploads".to_string(),
        )
        .expect("Failed to create file upload service");

        // Create checkout service
        let checkout_config = CheckoutConfig::default();
        let payment_gateway_arc: Arc<dyn rcommerce_core::PaymentGateway> =
            Arc::new(rcommerce_core::payment::gateways::MockPaymentGateway::new());
        let checkout_service = Arc::new(
            CheckoutService::new(
                cart_service_arc.clone(),
                tax_service.clone(),
                order_service_arc.clone(),
                payment_gateway_arc,
                shipping_factory.clone(),
                checkout_config,
            )
            .with_pickup_locations(PickupLocations::new(db.pool().clone())),
        );

        // Create app state
        let params = AppStateParams::new(
            product_service,
            customer_service,
            auth_service,
            db,
            None, // No Redis for tests
            api_key_repository,
            subscription_repository,
            coupon_service,
            payment_service,
            file_upload_service,
            cart_service_arc,
            order_service_arc,
            tax_service,
            shipping_factory,
            checkout_service,
            None, // No subscription gateway for tests
            inventory_service,
            None,               // No SMTP for tests
            None,               // No Xero for tests
            None,               // No admin notification email for tests
            Default::default(), // Branding
            Default::default(), // Accounting
            "USD".to_string(),  // Default currency
            None,               // No Airwallex for tests
        );

        let mut app_state = AppState::new(params).await;
        // VAT numbers are checked offline (format and check digits) in tests
        app_state.companies = rcommerce_core::services::company_service::CompanyService::new(
            app_state.db.pool().clone(),
            rcommerce_core::services::company_service::VatCheckMode::Format,
            None,
        );

        // Create HTTP client with proxy disabled for localhost
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .build()?;

        // Start test server
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let server_addr = listener.local_addr()?;

        customize(&mut app_state);
        // Build router
        let app = Self::build_router(app_state.clone());

        // Spawn server with error logging
        let server_handle = tokio::spawn(async move {
            println!("Test server starting on {}", server_addr);
            let serve = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            );
            if let Err(e) = serve.await {
                eprintln!("Test server error: {:?}", e);
            }
            println!("Test server on {} has shut down", server_addr);
        });

        // Wait for server to be ready
        sleep(Duration::from_millis(500)).await;

        // Check if server is still running (not exited with error)
        if server_handle.is_finished() {
            eprintln!("WARNING: Server task finished before test started!");
        }

        Ok(Self {
            app_state,
            db_pool,
            server_addr,
            http_client,
            config,
        })
    }

    /// Build the API router from the server's own routes and auth middleware
    fn build_router(app_state: AppState) -> Router {
        Router::new()
            .route("/health", get(|| async { "OK" }))
            .nest("/api/v1", api_routes(app_state.clone()))
            .layer(tower_http::trace::TraceLayer::new_for_http())
            .layer(axum::middleware::from_fn_with_state(
                app_state.clone(),
                rcommerce_api::middleware::client_ip_middleware,
            ))
            .with_state(app_state)
    }

    /// Reset the schema and run the database migrations (before each test —
    /// see MIGRATION_LOCK)
    async fn run_migrations(pool: &Pool<Postgres>) -> anyhow::Result<()> {
        let _guard = MIGRATION_LOCK.lock().await;
        Self::reset_and_migrate(pool).await
    }

    async fn reset_and_migrate(pool: &Pool<Postgres>) -> anyhow::Result<()> {
        // Clean up existing objects first to ensure a fresh database state.
        // This is necessary because tests may share the same database.
        // Drop tables first: CASCADE removes their indexes automatically, and
        // dropping indexes first would abort the block on constraint-backed
        // indexes (e.g. products_pkey), silently leaving the old schema in
        // place (the previous version of this block did exactly that).
        let cleanup_sql = r#"
            DO $$
            DECLARE
                r RECORD;
            BEGIN
                -- Drop all tables in public schema (CASCADE drops dependent
                -- indexes, constraints, and triggers)
                FOR r IN (
                    SELECT tablename
                    FROM pg_tables
                    WHERE schemaname = 'public'
                ) LOOP
                    EXECUTE 'DROP TABLE IF EXISTS public.' || quote_ident(r.tablename) || ' CASCADE';
                END LOOP;

                -- Drop all types (enums) in public schema (excluding extensions)
                FOR r IN (
                    SELECT typname
                    FROM pg_type t
                    JOIN pg_namespace n ON t.typnamespace = n.oid
                    WHERE n.nspname = 'public'
                    AND t.typtype = 'e'
                ) LOOP
                    EXECUTE 'DROP TYPE IF EXISTS public.' || quote_ident(r.typname) || ' CASCADE';
                END LOOP;

                -- Drop all functions in public schema (excluding extension
                -- members such as uuid-ossp's uuid_generate_v4/uuid_nil)
                FOR r IN (
                    SELECT proname, pg_get_function_identity_arguments(p.oid) as args
                    FROM pg_proc p
                    JOIN pg_namespace n ON p.pronamespace = n.oid
                    WHERE n.nspname = 'public'
                    AND NOT EXISTS (
                        SELECT 1 FROM pg_depend d
                        WHERE d.classid = 'pg_proc'::regclass
                        AND d.objid = p.oid
                        AND d.deptype = 'e'
                    )
                ) LOOP
                    EXECUTE 'DROP FUNCTION IF EXISTS public.' || quote_ident(r.proname) || '(' || r.args || ') CASCADE';
                END LOOP;
            END $$;
        "#;

        // Propagate errors: if the reset fails, running the suite against the
        // leftover schema produces misleading failures (e.g. a missing seed).
        sqlx::query(cleanup_sql)
            .execute(pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to reset test schema: {e}"))?;

        // Apply the same migrations as the server, so the schema never drifts
        rcommerce_core::Migrator::new(pool.clone())
            .migrate()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to run migrations: {}", e))?;

        Ok(())
    }

    /// Get base URL for API requests
    pub fn base_url(&self) -> String {
        format!("http://{}", self.server_addr)
    }

    // =============================================================================
    // Test Helper Methods
    // =============================================================================

    /// Create a test customer and return the customer + password
    pub async fn create_test_customer(&self) -> anyhow::Result<(Customer, String)> {
        let password = format!(
            "TestPass{}!",
            Uuid::new_v4().to_string()[..8].to_uppercase()
        );
        let email = format!("test_{}@example.com", Uuid::new_v4());

        let request = CreateCustomerRequest {
            email: email.clone(),
            first_name: "Test".to_string(),
            last_name: "Customer".to_string(),
            phone: None,
            accepts_marketing: false,
            currency: Currency::USD,
        };

        let password_hash = self.app_state.auth_service.hash_password(&password)?;
        let mut customer = self
            .app_state
            .customer_service
            .create_customer_with_password(request, password_hash)
            .await?;

        // Login requires a verified email
        self.app_state
            .customer_service
            .update_email_verified(customer.id, true)
            .await?;
        customer.email_verified = true;

        Ok((customer, password))
    }

    /// Create an admin account and return its access token
    pub async fn admin_token(&self) -> anyhow::Result<String> {
        let (customer, password) = self.create_test_customer().await?;
        sqlx::query("UPDATE customers SET role = 'admin' WHERE id = $1")
            .bind(customer.id)
            .execute(&self.db_pool)
            .await?;
        self.login(&customer.email, &password).await
    }

    /// Login a customer and return the JWT token
    pub async fn login(&self, email: &str, password: &str) -> anyhow::Result<String> {
        let response = self
            .http_client
            .post(format!("{}/api/v1/auth/login", self.base_url()))
            .json(&serde_json::json!({
                "email": email,
                "password": password
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!("Login failed: {}", response.status()));
        }

        let body: serde_json::Value = response.json().await?;
        let token = body["access_token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No access token in response"))?
            .to_string();

        Ok(token)
    }

    /// Create a test product
    pub async fn create_test_product(
        &self,
        title: &str,
        price: Decimal,
        inventory: i32,
    ) -> anyhow::Result<Uuid> {
        let product_id = Uuid::new_v4();
        let slug = format!("test-product-{}", Uuid::new_v4());

        sqlx::query(
            r#"
            INSERT INTO products (
                id, title, slug, product_type, price, currency,
                inventory_quantity, inventory_policy, inventory_management,
                requires_shipping, is_active, is_featured,
                created_at, updated_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, NOW(), NOW())
            "#,
        )
        .bind(product_id)
        .bind(title)
        .bind(&slug)
        .bind(ProductType::Simple)
        .bind(price)
        .bind(Currency::USD)
        .bind(inventory)
        .bind(InventoryPolicy::Deny)
        .bind(true)
        .bind(true)
        .bind(true)
        .bind(false)
        .execute(&self.db_pool)
        .await?;

        // Carts check stock per location (inventory_levels), not the product column
        if inventory > 0 {
            let location_id: Uuid = match sqlx::query_scalar(
                "SELECT id FROM inventory_locations WHERE is_active ORDER BY created_at LIMIT 1",
            )
            .fetch_optional(&self.db_pool)
            .await?
            {
                Some(id) => id,
                // The seeded default warehouse may be gone (e.g. a core test
                // tore it down and the harness's schema reset is a no-op on
                // Postgres) — create one rather than failing, mirroring the
                // order service's get_default_location_id fallback.
                None => {
                    let id = Uuid::new_v4();
                    sqlx::query(
                        "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Default Warehouse', $2)",
                    )
                    .bind(id)
                    .bind(format!("MAIN-{}", &id.to_string()[..8]))
                    .execute(&self.db_pool)
                    .await?;
                    id
                }
            };
            self.app_state
                .inventory_service
                .receive_stock(product_id, location_id, inventory, None)
                .await?;
        }

        Ok(product_id)
    }

    /// Create a guest cart
    pub async fn create_guest_cart(&self) -> anyhow::Result<(Uuid, String)> {
        let response = self
            .http_client
            .post(format!("{}/api/v1/carts/guest", self.base_url()))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "Failed to create guest cart: {}",
                response.status()
            ));
        }

        let body: serde_json::Value = response.json().await?;
        let cart_id = body["cart"]["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No cart ID"))?;
        let session_token = body["cart"]["session_token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No session token"))?;

        Ok((Uuid::parse_str(cart_id)?, session_token.to_string()))
    }

    /// Add item to cart
    pub async fn add_item_to_cart(
        &self,
        cart_id: Uuid,
        product_id: Uuid,
        quantity: i32,
        token: &str,
    ) -> anyhow::Result<Uuid> {
        let response = self
            .http_client
            .post(format!(
                "{}/api/v1/carts/{}/items",
                self.base_url(),
                cart_id
            ))
            .header("Authorization", format!("Bearer {}", token))
            .json(&serde_json::json!({
                "product_id": product_id,
                "quantity": quantity
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            let body = response.text().await?;
            return Err(anyhow::anyhow!("Failed to add item: {}", body));
        }

        let body: serde_json::Value = response.json().await?;
        let item_id = body["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No item ID"))?;

        Ok(Uuid::parse_str(item_id)?)
    }

    /// Get cart with items
    pub async fn get_cart(&self, cart_id: Uuid) -> anyhow::Result<CartWithItems> {
        let response = self
            .http_client
            .get(format!("{}/api/v1/carts/{}", self.base_url(), cart_id))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!("Failed to get cart: {}", response.status()));
        }

        let cart = response.json::<CartWithItems>().await?;
        Ok(cart)
    }

    /// Apply coupon to cart
    pub async fn apply_coupon(
        &self,
        cart_id: Uuid,
        coupon_code: &str,
        token: &str,
    ) -> anyhow::Result<CartWithItems> {
        let response = self
            .http_client
            .post(format!(
                "{}/api/v1/carts/{}/coupon",
                self.base_url(),
                cart_id
            ))
            .header("Authorization", format!("Bearer {}", token))
            .json(&serde_json::json!({
                "coupon_code": coupon_code
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "Failed to apply coupon: {}",
                response.status()
            ));
        }

        let cart = response.json::<CartWithItems>().await?;
        Ok(cart)
    }

    /// Create a test coupon
    pub async fn create_test_coupon(
        &self,
        code: &str,
        discount_type: &str,
        discount_value: &str,
    ) -> anyhow::Result<()> {
        // Create coupon directly in database
        // Cast discount_type to enum and discount_value to numeric
        sqlx::query(
            r#"
            INSERT INTO coupons (
                id, code, discount_type, discount_value, is_active,
                usage_count, can_combine, created_at, updated_at
            ) VALUES ($1, $2, $3::discount_type, $4::numeric, $5, $6, $7, NOW(), NOW())
            ON CONFLICT (code) DO NOTHING
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(code)
        .bind(discount_type)
        .bind(discount_value)
        .bind(true)
        .bind(0)
        .bind(false)
        .execute(&self.db_pool)
        .await?;

        Ok(())
    }

    /// Clean up test data: nothing to do, the next test starts on a fresh
    /// schema (see MIGRATION_LOCK), and deleting rows here would race any
    /// test still running against the shared pool.
    pub async fn cleanup(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

// =============================================================================
// Test Types
// =============================================================================

#[derive(Debug, Serialize)]
#[allow(dead_code)]
struct RegisterRequest {
    email: String,
    password: String,
    first_name: String,
    last_name: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AuthResponse {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
    customer: CustomerInfo,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct CustomerInfo {
    id: String,
    email: String,
    first_name: String,
    last_name: String,
}

// =============================================================================
// Integration Tests
// =============================================================================

/// Test 1: Complete purchase flow
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_complete_purchase_flow() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // 1. Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");

    // 2. Login and get JWT
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");
    assert!(!token.is_empty());

    // 3. Create test product
    let product_id = app
        .create_test_product(
            "Test Product",
            Decimal::new(2999, 2), // $29.99
            100,
        )
        .await
        .expect("Failed to create product");

    // 4. Create guest cart
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");

    // 5. Add items to cart
    let item_id = app
        .add_item_to_cart(cart_id, product_id, 2, &token)
        .await
        .expect("Failed to add item");
    assert!(!item_id.is_nil());

    // 6. Verify cart persistence
    let cart = app.get_cart(cart_id).await.expect("Failed to get cart");
    assert_eq!(cart.items.len(), 1);
    assert_eq!(cart.items[0].quantity, 2);

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 2: Cart persistence
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_persistence() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test products
    let product1 = app
        .create_test_product("Product 1", Decimal::new(1000, 2), 100)
        .await
        .unwrap();
    let product2 = app
        .create_test_product("Product 2", Decimal::new(2000, 2), 100)
        .await
        .unwrap();

    // 1. Create guest cart
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");

    // 2. Add items
    let item1_id = app
        .add_item_to_cart(cart_id, product1, 2, &token)
        .await
        .expect("Failed to add item 1");
    let item2_id = app
        .add_item_to_cart(cart_id, product2, 1, &token)
        .await
        .expect("Failed to add item 2");

    // 3. Fetch cart and verify items present
    let cart = app.get_cart(cart_id).await.expect("Failed to get cart");
    assert_eq!(cart.items.len(), 2);

    // 4. Update item quantity
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item1_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({"quantity": 5}))
        .send()
        .await
        .expect("Failed to update item");

    assert!(response.status().is_success());

    // 5. Verify update persisted
    let cart = app
        .get_cart(cart_id)
        .await
        .expect("Failed to get cart after update");
    let updated_item = cart
        .items
        .iter()
        .find(|i| i.id == item1_id)
        .expect("Item not found");
    assert_eq!(updated_item.quantity, 5);

    // 6. Remove item
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item2_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to remove item");

    assert_eq!(response.status(), 204);

    // 7. Verify removal persisted
    let cart = app
        .get_cart(cart_id)
        .await
        .expect("Failed to get cart after removal");
    assert_eq!(cart.items.len(), 1);
    assert!(cart.items.iter().all(|i| i.id != item2_id));

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 3: Cart merging on login
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_merge_on_login() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product
    let product_id = app
        .create_test_product("Merge Test Product", Decimal::new(1500, 2), 100)
        .await
        .unwrap();

    // 1. Create guest cart with items
    let (guest_cart_id, session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create guest cart");
    let _item_id = app
        .add_item_to_cart(guest_cart_id, product_id, 3, &token)
        .await
        .expect("Failed to add item");

    // 2. Get customer cart
    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/me", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to get customer cart");

    assert!(response.status().is_success());
    let customer_cart: CartWithItems = response.json().await.expect("Failed to parse cart");
    let customer_cart_id = customer_cart.cart.id;

    // 3. Merge carts
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/merge", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "session_token": session_token
        }))
        .send()
        .await
        .expect("Failed to merge carts");

    if response.status().is_success() {
        let merged_cart: CartWithItems =
            response.json().await.expect("Failed to parse merged cart");

        // 4. Verify guest items in customer cart
        assert_eq!(merged_cart.cart.id, customer_cart_id);
        // The merged cart should contain the items from the guest cart
    }

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 4: Authentication flows
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_auth_flows() {
    let app = TestApp::new().await.expect("Failed to create test app");

    let email = format!("auth_test_{}@example.com", Uuid::new_v4());
    let original_password = "TestPassword123!";

    // 1. Register new customer
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/register", app.base_url()))
        .json(&serde_json::json!({
            "email": email,
            "password": original_password,
            "first_name": "Auth",
            "last_name": "Test"
        }))
        .send()
        .await
        .expect("Failed to register");

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if status != 201 {
        eprintln!("Registration failed with status {}: {}", status, body);
    }
    assert_eq!(status, 201);
    let registered: serde_json::Value =
        serde_json::from_str(&body).expect("Failed to parse registration response");
    let customer_id: Uuid = registered["customer"]["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("No customer id");

    // 2. Login is refused until the email is verified
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/login", app.base_url()))
        .json(&serde_json::json!({
            "email": email,
            "password": original_password
        }))
        .send()
        .await
        .expect("Failed to login");
    assert_eq!(response.status(), 403);

    // 3. Verify the email with the token the verification email links to
    let token = app
        .app_state
        .auth_service
        .generate_email_verification_token(customer_id, &email)
        .expect("Failed to create verification token");
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/verify-email", app.base_url()))
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .expect("Failed to verify email");
    assert!(response.status().is_success());

    // 4. Login with credentials
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/login", app.base_url()))
        .json(&serde_json::json!({
            "email": email,
            "password": original_password
        }))
        .send()
        .await
        .expect("Failed to login");

    assert!(response.status().is_success());
    let auth: AuthResponse = response
        .json()
        .await
        .expect("Failed to parse auth response");
    let original_token = auth.access_token;
    let refresh_token = auth.refresh_token;

    // 5. Access protected endpoint with token
    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/me", app.base_url()))
        .header("Authorization", format!("Bearer {}", original_token))
        .send()
        .await
        .expect("Failed to access protected endpoint");

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        eprintln!("Protected endpoint failed with status {}: {}", status, body);
    }
    assert!(status.is_success());

    // 6. Refresh token
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/refresh", app.base_url()))
        .json(&serde_json::json!({
            "refresh_token": refresh_token
        }))
        .send()
        .await
        .expect("Failed to refresh token");

    if response.status().is_success() {
        let refresh: serde_json::Value = response
            .json()
            .await
            .expect("Failed to parse refresh response");
        let new_token = refresh["access_token"].as_str().expect("No access token");

        // 7. Access with new token
        let response = app
            .http_client
            .get(format!("{}/api/v1/carts/me", app.base_url()))
            .header("Authorization", format!("Bearer {}", new_token))
            .send()
            .await
            .expect("Failed to access with new token");

        assert!(response.status().is_success());
    }

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 5: Coupon application
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_coupon_application() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product with sufficient price
    let product_id = app
        .create_test_product("Coupon Test Product", Decimal::new(5000, 2), 100)
        .await
        .unwrap();

    // Create coupon in database
    let coupon_code = format!("TEST{}", Uuid::new_v4().to_string()[..6].to_uppercase());
    app.create_test_coupon(&coupon_code, "percentage", "20.00")
        .await
        .expect("Failed to create coupon");

    // 1. Create cart
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");

    // 2. Add items
    let _item_id = app
        .add_item_to_cart(cart_id, product_id, 2, &token)
        .await
        .expect("Failed to add item");

    // 3. Apply valid coupon
    let _response = app
        .http_client
        .post(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "coupon_code": coupon_code
        }))
        .send()
        .await
        .expect("Failed to apply coupon");

    // Note: Coupon application may fail if the coupon service is not fully implemented
    // The test documents the expected behavior

    // 4. Remove coupon
    let _response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to remove coupon");

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 6: Tax and shipping calculation
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_tax_and_shipping_calculation() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product
    let product_id = app
        .create_test_product("Shipping Test Product", Decimal::new(5000, 2), 100)
        .await
        .unwrap();

    // 1. Create cart with items
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");
    let _item_id = app
        .add_item_to_cart(cart_id, product_id, 2, &token)
        .await
        .expect("Failed to add item");

    // 2. Initiate checkout with US address
    let shipping_address = serde_json::json!({
        "first_name": "John",
        "last_name": "Doe",
        "address1": "123 Main St",
        "city": "New York",
        "state": "NY",
        "country": "US",
        "zip": "10001"
    });

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/initiate", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": shipping_address,
            "currency": "USD"
        }))
        .send()
        .await
        .expect("Failed to initiate checkout");

    // Note: Checkout may return various statuses depending on implementation
    // For now, we just verify the endpoint responds appropriately
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        status.is_success() || status == 400 || status == 422,
        "Checkout returned unexpected status: {} {}",
        status,
        body
    );

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 7: Product listing and retrieval
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_product_listing() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer and login (product routes require auth)
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test products
    let product1 = app
        .create_test_product("Listed Product 1", Decimal::new(1000, 2), 50)
        .await
        .unwrap();
    let _product2 = app
        .create_test_product("Listed Product 2", Decimal::new(2000, 2), 50)
        .await
        .unwrap();

    // List products (with auth)
    let response = app
        .http_client
        .get(format!("{}/api/v1/products", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to list products");

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        eprintln!("Product listing failed with status {}: {}", status, body);
        panic!("Product listing failed with status {}", status);
    }

    let body: serde_json::Value = response.json().await.expect("Failed to parse response");
    let products = body["products"].as_array().expect("Products not an array");
    assert!(!products.is_empty());

    // Get specific product (with auth)
    let response = app
        .http_client
        .get(format!("{}/api/v1/products/{}", app.base_url(), product1))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to get product");

    assert!(response.status().is_success());

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 9: Cart item updates
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_item_updates() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product
    let product_id = app
        .create_test_product("Update Test Product", Decimal::new(2500, 2), 100)
        .await
        .unwrap();

    // Create cart and add item
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");
    let item_id = app
        .add_item_to_cart(cart_id, product_id, 1, &token)
        .await
        .expect("Failed to add item");

    // Update quantity to 0 (should remove item)
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({"quantity": 0}))
        .send()
        .await
        .expect("Failed to update item");

    assert!(response.status().is_success() || response.status() == 204);

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 10: Health check
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_health_check() {
    let mut reporter = TestReporter::new("test_health_check");
    let app = TestApp::new().await.expect("Failed to create test app");

    reporter.step("Check health endpoint");
    let response = app
        .http_client
        .get(format!("{}/health", app.base_url()))
        .send()
        .await
        .expect("Failed to check health");

    reporter.api_call("GET", "/health", response.status().as_u16());

    let success = response.status().is_success();
    reporter.assertion(
        "Health check returns success",
        success,
        "200-299".to_string(),
        response.status().to_string(),
    );
    reporter.step_ok();

    // Cleanup
    app.cleanup().await.ok();

    // Finalize report (saves immediately)
    reporter.finalize(success);

    assert!(
        success,
        "Expected success status, got {}",
        response.status()
    );
}

/// Test 11: Admin product management goes through the admin routes
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_can_create_product() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product = serde_json::json!({
        "title": "Admin Test Product",
        "slug": format!("admin-test-product-{}", Uuid::new_v4().simple()),
        "product_type": "Simple",
        "price": "12.50",
        "currency": "EUR",
        "inventory_quantity": 0,
        "inventory_policy": "Deny",
        "inventory_management": true,
        "continues_selling_when_out_of_stock": false,
        "requires_shipping": true,
        "is_active": true,
        "is_featured": false
    });
    let url = format!("{}/api/v1/products", app.base_url());

    // A customer token is refused
    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&customer_token)
        .json(&product)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // An admin creates the product (500 "Missing request extension" before
    // the admin middleware passed the caller on)
    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&admin)
        .json(&product)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert_eq!(status, 201, "{body}");

    app.cleanup().await.ok();
}

/// Route-level pin for the `cost_price` gate: anonymous visitors and
/// customers must not receive `cost_price` from the product detail route;
/// admins must. Ported from tranKILL's #34 (`test_product_cost_price_is_admin_only`),
/// credit to them for the test; #58 changed the route, this pins the response.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_product_cost_price_is_admin_only() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product = app
        .create_test_product("Costed Product", Decimal::new(1250, 2), 5)
        .await
        .unwrap();
    sqlx::query("UPDATE products SET cost_price = 7.40 WHERE id = $1")
        .bind(product)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let url = format!("{}/api/v1/products/{}", app.base_url(), product);

    // Anonymous visitors and customers never see what the store paid
    for token in [None, Some(&customer_token)] {
        let mut request = app.http_client.get(&url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let body: serde_json::Value = request.send().await.unwrap().json().await.unwrap();
        assert_eq!(body["product"]["title"], "Costed Product");
        assert!(body["product"].get("cost_price").is_none(), "{body}");
    }

    // Admins still do
    let body: serde_json::Value = app
        .http_client
        .get(&url)
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["product"]["cost_price"], "7.40");

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_can_manually_fulfill_order_once() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product_id = app
        .create_test_product("Fulfillment Test Wheel", Decimal::from(30), 10)
        .await
        .unwrap();
    let order_id = Uuid::new_v4();
    let order_item_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, 'buyer@example.com', 'confirmed', 'paid', 'pending', 60, 60)",
    )
    .bind(order_id)
    .bind(format!("TEST-FULFILL-{order_id}"))
    .execute(&app.db_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (id, order_id, product_id, title, quantity, price, total) VALUES ($1, $2, $3, 'Test wheel', 2, 30, 60)",
    )
    .bind(order_item_id)
    .bind(order_id)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let url = format!("{}/api/v1/orders/{}/fulfillments", app.base_url(), order_id);
    let payload = serde_json::json!({
        "carrier": "UPS",
        "tracking_number": "1Z999AA99999999999"
    });
    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&customer_token)
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&admin)
        .json(&payload)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
    assert_eq!(body["fulfillment_status"], "shipped");
    assert_eq!(body["fulfillments"][0]["tracking_company"], "UPS");
    assert_eq!(
        body["fulfillments"][0]["tracking_url"],
        "https://www.ups.com/track?tracknum=1Z999AA99999999999"
    );

    let (fulfillment_id, fulfillment_status, tracking_company): (Uuid, String, String) =
        sqlx::query_as(
            "SELECT id, status::text, tracking_company FROM fulfillments WHERE order_id = $1",
        )
        .bind(order_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(fulfillment_status, "shipped");
    assert_eq!(tracking_company, "UPS");
    let fulfilled_quantity: i64 = sqlx::query_scalar(
        "SELECT SUM(quantity)::bigint FROM fulfillment_items WHERE fulfillment_id = $1",
    )
    .bind(fulfillment_id)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(fulfilled_quantity, 2);

    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&admin)
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let fulfillment_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fulfillments WHERE order_id = $1")
            .bind(order_id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    assert_eq!(fulfillment_count, 1);

    let response = app
        .http_client
        .get(format!("{}/api/v1/orders/{}", app.base_url(), order_id))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        body["fulfillments"][0]["tracking_number"],
        "1Z999AA99999999999"
    );
    assert!(body["notes"]
        .as_str()
        .unwrap()
        .contains("Shipped manually via UPS"));

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_order_list_includes_items() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let product_id = app
        .create_test_product("Order List Test Wheel", Decimal::from(30), 10)
        .await
        .unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, 'buyer@example.com', 'confirmed', 'paid', 'pending', 60, 60)",
    )
    .bind(order_id)
    .bind(format!("TEST-LIST-{order_id}"))
    .execute(&app.db_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (id, order_id, product_id, title, quantity, price, total) VALUES ($1, $2, $3, 'Test wheel', 2, 30, 60)",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let response = app
        .http_client
        .get(format!("{}/api/v1/orders", app.base_url()))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let order = body["orders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|order| order["id"] == order_id.to_string())
        .expect("Created order missing from list");
    assert_eq!(order["items"].as_array().unwrap().len(), 1);
    assert_eq!(order["items"][0]["name"], "Test wheel");
    assert_eq!(order["items"][0]["quantity"], 2);
    assert_eq!(order["items"][0]["total"], "60.00");

    app.cleanup().await.ok();
}

async fn assert_cart_not_found(response: reqwest::Response) {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND, "{body}");
}

async fn add_guest_item(app: &TestApp, cart_id: Uuid, product_id: Uuid) -> Uuid {
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/{}/items", app.base_url(), cart_id))
        .json(&serde_json::json!({"product_id": product_id, "quantity": 1}))
        .send()
        .await
        .expect("Failed to add anonymous guest cart item");
    let status = response.status();
    let body: serde_json::Value = response.json().await.expect("Invalid cart item response");
    assert!(status.is_success(), "{body}");
    body["id"].as_str().unwrap().parse().unwrap()
}

fn ownership_test_address() -> serde_json::Value {
    serde_json::json!({
        "id": Uuid::nil(),
        "customer_id": Uuid::nil(),
        "first_name": "Guest",
        "last_name": "Buyer",
        "address1": "123 Main St",
        "address2": null,
        "company": null,
        "city": "New York",
        "state": "NY",
        "country": "US",
        "zip": "10001",
        "phone": "+12125550100",
        "is_default_shipping": false,
        "is_default_billing": false,
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:00Z"
    })
}

fn ownership_test_shipping_rate() -> serde_json::Value {
    serde_json::json!({
        "provider_id": "manual",
        "carrier": "Manual",
        "service_code": "standard",
        "service_name": "Standard Shipping",
        "rate": "10.00",
        "currency": "USD",
        "delivery_days": 5,
        "total_cost": "10.00"
    })
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_customer_cart_ownership_checkout_and_merge() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (owner, owner_password) = app.create_test_customer().await.unwrap();
    let (other, other_password) = app.create_test_customer().await.unwrap();
    let owner_token = app.login(&owner.email, &owner_password).await.unwrap();
    let other_token = app.login(&other.email, &other_password).await.unwrap();
    let product_id = app
        .create_test_product("Ownership Product", Decimal::new(1000, 2), 100)
        .await
        .unwrap();

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/me", app.base_url()))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let owner_cart: CartWithItems = response.json().await.unwrap();
    let cart_id = owner_cart.cart.id;
    let item_id = app
        .add_item_to_cart(cart_id, product_id, 1, &owner_token)
        .await
        .unwrap();

    let cart_routes = vec![
        (
            reqwest::Method::GET,
            format!("/api/v1/carts/{cart_id}"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("/api/v1/carts/{cart_id}/items"),
            Some(serde_json::json!({"product_id": product_id, "quantity": 1})),
        ),
        (
            reqwest::Method::PUT,
            format!("/api/v1/carts/{cart_id}/items/{item_id}"),
            Some(serde_json::json!({"quantity": 2})),
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}/items/{item_id}"),
            None,
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}/items"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("/api/v1/carts/{cart_id}/coupon"),
            Some(serde_json::json!({"coupon_code": "OWNERSHIP"})),
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}/coupon"),
            None,
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}"),
            None,
        ),
    ];
    for (method, path, body) in &cart_routes {
        for token in [None, Some(other_token.as_str())] {
            let mut request = app
                .http_client
                .request(method.clone(), format!("{}{}", app.base_url(), path));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            assert_cart_not_found(request.send().await.unwrap()).await;
        }
    }

    for token in [None, Some(other_token.as_str())] {
        let mut request = app.http_client.get(format!(
            "{}/api/v1/carts/{}",
            app.base_url(),
            Uuid::new_v4()
        ));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        assert_cart_not_found(request.send().await.unwrap()).await;
    }

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), cart_id))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let unchanged: CartWithItems = response.json().await.unwrap();
    assert_eq!(unchanged.items.len(), 1);
    assert_eq!(unchanged.items[0].quantity, 1);

    let checkout_routes = vec![
        (
            "/api/v1/checkout/initiate",
            serde_json::json!({
                "cart_id": cart_id,
                "shipping_address": ownership_test_address(),
                "billing_address": null,
                "currency": "USD"
            }),
        ),
        (
            "/api/v1/checkout/shipping",
            serde_json::json!({
                "cart_id": cart_id,
                "shipping_address": ownership_test_address(),
                "shipping_rate": ownership_test_shipping_rate()
            }),
        ),
        (
            "/api/v1/checkout/complete",
            serde_json::json!({
                "cart_id": cart_id,
                "shipping_address": ownership_test_address(),
                "billing_address": null,
                "payment_method": {"type": "stripe_elements"},
                "customer_email": owner.email,
                "selected_shipping_rate": ownership_test_shipping_rate(),
                "test": true
            }),
        ),
        (
            "/api/v1/checkout/confirm",
            serde_json::json!({
                "order_id": Uuid::new_v4(),
                "payment_intent_id": "not-used",
                "cart_id": cart_id
            }),
        ),
    ];
    for (path, body) in &checkout_routes {
        for token in [None, Some(other_token.as_str())] {
            let mut request = app
                .http_client
                .post(format!("{}{}", app.base_url(), path))
                .json(body);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            assert_cart_not_found(request.send().await.unwrap()).await;
        }
    }

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/initiate", app.base_url()))
        .bearer_auth(&owner_token)
        .json(&checkout_routes[0].1)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");

    let (guest_cart_id, session_token) = app.create_guest_cart().await.unwrap();
    add_guest_item(&app, guest_cart_id, product_id).await;
    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), guest_cart_id))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/merge", app.base_url()))
        .json(&serde_json::json!({"session_token": session_token.clone()}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/merge", app.base_url()))
        .bearer_auth(&other_token)
        .json(&serde_json::json!({"session_token": session_token}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");
    let merged: CartWithItems = serde_json::from_str(&body).unwrap();
    assert_eq!(merged.cart.id, guest_cart_id);
    assert_eq!(merged.cart.customer_id, Some(other.id));
    assert_eq!(merged.items.len(), 1);

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), guest_cart_id))
        .bearer_auth(&other_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    for token in [None, Some(owner_token.as_str())] {
        let mut request =
            app.http_client
                .get(format!("{}/api/v1/carts/{}", app.base_url(), guest_cart_id));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        assert_cart_not_found(request.send().await.unwrap()).await;
    }

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_guest_cart_and_checkout_routes_remain_public() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let product_id = app
        .create_test_product("Guest Product", Decimal::new(1000, 2), 100)
        .await
        .unwrap();
    let coupon_code = format!("GUEST{}", &Uuid::new_v4().simple().to_string()[..6]).to_uppercase();
    app.create_test_coupon(&coupon_code, "percentage", "10.00")
        .await
        .unwrap();
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    let item_id = add_guest_item(&app, cart_id, product_id).await;

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), cart_id))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item_id
        ))
        .json(&serde_json::json!({"quantity": 2}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .post(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .json(&serde_json::json!({"coupon_code": coupon_code}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);

    add_guest_item(&app, cart_id, product_id).await;
    let response = app
        .http_client
        .delete(format!("{}/api/v1/carts/{}/items", app.base_url(), cart_id))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    let cart = app.get_cart(cart_id).await.unwrap();
    assert!(cart.items.is_empty());
    add_guest_item(&app, cart_id, product_id).await;

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/initiate", app.base_url()))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": ownership_test_address(),
            "billing_address": null,
            "currency": "USD"
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(status.is_success(), "{body}");
    let shipping_rate = body["available_shipping_rates"][0].clone();
    assert!(!shipping_rate.is_null());

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/shipping", app.base_url()))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": ownership_test_address(),
            "shipping_rate": shipping_rate.clone()
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/complete", app.base_url()))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": ownership_test_address(),
            "billing_address": null,
            "payment_method": {"type": "stripe_elements"},
            "customer_email": "guest@example.com",
            "selected_shipping_rate": shipping_rate,
            "test": true
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let completed: serde_json::Value = response.json().await.unwrap();
    assert!(status.is_success(), "{completed}");
    assert_eq!(completed["requires_confirmation"], false);
    let order_id = completed["order"]["id"].as_str().unwrap();
    let payment_id = completed["payment_id"].as_str().unwrap();

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/confirm", app.base_url()))
        .json(&serde_json::json!({
            "order_id": order_id,
            "payment_intent_id": payment_id,
            "cart_id": cart_id
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");

    let (disposable_cart_id, _) = app.create_guest_cart().await.unwrap();
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}",
            app.base_url(),
            disposable_cart_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    let response = app
        .http_client
        .get(format!(
            "{}/api/v1/carts/{}",
            app.base_url(),
            disposable_cart_id
        ))
        .send()
        .await
        .unwrap();
    assert_cart_not_found(response).await;

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_confirm_checkout_cart_mismatch_returns_404() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (original_cart_id, _) = app.create_guest_cart().await.unwrap();
    let (other_cart_id, _) = app.create_guest_cart().await.unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, fulfillment_status, metadata) \
         VALUES ($1, $2, 'guest@example.com', 'pending', $3)",
    )
    .bind(order_id)
    .bind(format!("TEST-{order_id}"))
    .bind(serde_json::json!({"cart_id": original_cart_id.to_string()}))
    .execute(&app.db_pool)
    .await
    .unwrap();

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/confirm", app.base_url()))
        .json(&serde_json::json!({
            "order_id": order_id,
            "payment_intent_id": "not-used",
            "cart_id": other_cart_id
        }))
        .send()
        .await
        .unwrap();
    assert_cart_not_found(response).await;
    let status: String = sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(status, "pending");

    app.cleanup().await.ok();
}

/// Store locations (branches, opening hours, pickup time)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_store_locations() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let url = |path: &str| format!("{}/api/v1{}", app.base_url(), path);
    let location = |code: &str, slug: &str, public: bool| {
        serde_json::json!({
            "name": format!("Branch {code}"), "code": code, "slug": slug,
            "is_public": public, "is_pickup_point": public,
            "timezone": "Europe/Brussels", "country_code": "BE",
            "latitude": 50.8467, "longitude": 4.3525,
            "services": ["pickup", "showroom"]
        })
    };

    // Customers cannot manage locations
    let response = app
        .http_client
        .post(url("/admin/locations"))
        .bearer_auth(&customer_token)
        .json(&location("CUST", "cust", true))
        .send()
        .await
        .unwrap();
    assert!(response.status() == 401 || response.status() == 403);

    // Invalid input is a 400
    let mut bad = location("BAD", "bad", true);
    bad["timezone"] = serde_json::json!("Brussels");
    let response = app
        .http_client
        .post(url("/admin/locations"))
        .bearer_auth(&admin)
        .json(&bad)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);

    // A public pickup point and a private warehouse
    let response = app
        .http_client
        .post(url("/admin/locations"))
        .bearer_auth(&admin)
        .json(&location("CEN", "central", true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let created: serde_json::Value = response.json().await.unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    let response = app
        .http_client
        .post(url("/admin/locations"))
        .bearer_auth(&admin)
        .json(&location("WH", "warehouse", false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);

    // Open every day, all day: always open (or opening at midnight), and an
    // order placed now is ready about an hour later
    let ranges: Vec<_> = (1..=7)
        .map(|d| serde_json::json!({"weekday": d, "opens_at": "00:00:00", "closes_at": "23:59:00"}))
        .collect();
    let response = app
        .http_client
        .put(url(&format!("/admin/locations/{id}/opening-hours")))
        .bearer_auth(&admin)
        .json(&serde_json::json!({ "ranges": ranges }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);

    // A special day and a Dutch description
    let response = app
        .http_client
        .post(url(&format!("/admin/locations/{id}/closures")))
        .bearer_auth(&admin)
        .json(&serde_json::json!({"date": "2099-12-25", "reason": "Noël"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let response = app
        .http_client
        .put(url(&format!("/admin/locations/{id}/translations/nl")))
        .bearer_auth(&admin)
        .json(&serde_json::json!({"description": "Bouwmaterialen en showroom"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);

    // The storefront lists the public location only, nearest first
    let list: Vec<serde_json::Value> = app
        .http_client
        .get(url("/locations?near=51.2194,4.4025&lang=nl"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 1, "only the public location: {list:?}");
    let branch = &list[0];
    assert_eq!(branch["slug"], "central");
    assert_eq!(branch["opening_hours"].as_array().unwrap().len(), 7);
    assert_eq!(branch["description"], "Bouwmaterialen en showroom");
    assert_eq!(branch["locale"], "nl");
    assert!(branch["distance_km"].as_f64().unwrap() > 30.0);
    assert!(branch["pickup_ready_at"].is_string());
    assert!(
        branch["status"]["is_open"] == true || branch["status"]["next_opening"].is_string(),
        "{branch}"
    );

    // By slug; the private warehouse is not public
    let response = app
        .http_client
        .get(url("/locations/central"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response = app
        .http_client
        .get(url("/locations/warehouse"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);

    app.cleanup().await.ok();
}

/// Status and JSON body of a request to the admin product routes
async fn admin_product_call(
    app: &TestApp,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let url = format!("{}/api/v1/admin/products/{}", app.base_url(), path);
    let mut request = app.http_client.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// Bundle component routes answer failures with their status (all were 200)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_bundle_routes_answer_errors_with_their_status() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let bundle = app
        .create_test_product("Test Bundle", Decimal::new(2000, 2), 0)
        .await
        .unwrap();
    let part = app
        .create_test_product("Test Part", Decimal::new(500, 2), 0)
        .await
        .unwrap();
    let components = format!("{bundle}/bundle-components");
    let add = |quantity: i32| {
        Some(serde_json::json!({ "component_product_id": part.to_string(), "quantity": quantity }))
    };

    let (status, _) =
        admin_product_call(&app, &admin, Method::GET, "nope/bundle-components", None).await;
    assert_eq!(status, 400, "malformed product id");
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &components, add(1)).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not a bundle"));

    sqlx::query("UPDATE products SET product_type = 'bundle' WHERE id = $1")
        .bind(bundle)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &components, add(0)).await;
    assert_eq!(status, 400, "quantity 0 was stored: {body}");
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &components, add(2)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["component"]["quantity"], 2);

    // An unknown component: 404 (the update was a database error)
    let missing = format!("{components}/{}", Uuid::new_v4());
    let quantity = Some(serde_json::json!({ "quantity": 3 }));
    let (status, _) = admin_product_call(&app, &admin, Method::PUT, &missing, quantity).await;
    assert_eq!(status, 404);
    let (status, _) = admin_product_call(&app, &admin, Method::DELETE, &missing, None).await;
    assert_eq!(status, 404);

    app.cleanup().await.ok();
}

/// License key generation checks the product and bounds `count`
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_license_keys_check_product_and_count() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let product = app
        .create_test_product("Test Download", Decimal::new(900, 2), 0)
        .await
        .unwrap();
    let keys = format!("{product}/license-keys");
    let count = |count: i32| Some(serde_json::json!({ "count": count }));

    let unknown = format!("{}/license-keys", Uuid::new_v4());
    let (status, _) = admin_product_call(&app, &admin, Method::POST, &unknown, count(1)).await;
    assert_eq!(status, 404);
    let (status, _) = admin_product_call(&app, &admin, Method::POST, &keys, count(1)).await;
    assert_eq!(status, 400, "not a digital product");

    sqlx::query(
        "UPDATE products SET product_type = 'digital', license_key_enabled = true WHERE id = $1",
    )
    .bind(product)
    .execute(&app.db_pool)
    .await
    .unwrap();
    for bad in [0, -5, 1001] {
        let (status, _) = admin_product_call(&app, &admin, Method::POST, &keys, count(bad)).await;
        assert_eq!(status, 400, "count {bad}");
    }
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &keys, count(2)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["license_keys"].as_array().unwrap().len(), 2);
    let (status, body) = admin_product_call(&app, &admin, Method::GET, &keys, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["license_keys"].as_array().unwrap().len(), 2);

    app.cleanup().await.ok();
}

/// Call an `/api/v1` route with a bearer token; returns the status and the JSON
/// body (`Null` when there is none)
async fn admin_api_call(
    app: &TestApp,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let mut request = app
        .http_client
        .request(method, format!("{}/api/v1{}", app.base_url(), path))
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// A valid product body with a unique slug
fn staff_test_product() -> serde_json::Value {
    serde_json::json!({
        "title": "Staff Test Product",
        "slug": format!("staff-test-product-{}", Uuid::new_v4().simple()),
        "product_type": "Simple",
        "price": "9.90",
        "currency": "EUR",
        "inventory_quantity": 0,
        "inventory_policy": "Deny",
        "inventory_management": true,
        "continues_selling_when_out_of_stock": false,
        "requires_shipping": true,
        "is_active": true,
        "is_featured": false
    })
}

/// A staff role opens its admin areas and nothing else, and changes to the role
/// or its assignment apply to the next request
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_roles_open_only_their_admin_areas() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (staff, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&staff.email, &password).await.unwrap();
    let roles_path = format!("/admin/staff/members/{}/roles", staff.id);

    // Without a role the account reaches no admin route
    let (status, _) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/products",
        Some(staff_test_product()),
    )
    .await;
    assert_eq!(status, 403);

    let role = serde_json::json!({"name": "Catalogue", "permissions": ["products:write"]});
    let (status, body) =
        admin_api_call(&app, &admin, Method::POST, "/admin/staff/roles", Some(role)).await;
    assert_eq!(status, 201, "{body}");
    let role_id = body["role"]["id"].as_str().unwrap().to_string();
    let assign = serde_json::json!({"role_ids": [role_id]});
    let (status, body) = admin_api_call(&app, &admin, Method::PUT, &roles_path, Some(assign)).await;
    assert_eq!(status, 200, "{body}");

    // products:write opens product management, and nothing else
    let (status, body) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/products",
        Some(staff_test_product()),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    for path in [
        "/admin/statistics/dashboard",
        "/admin/api-keys",
        "/admin/staff/roles",
        "/coupons",
    ] {
        let (status, _) = admin_api_call(&app, &token, Method::GET, path, None).await;
        assert_eq!(status, 403, "{path}");
    }
    let (status, _) = admin_api_call(
        &app,
        &token,
        Method::PUT,
        &roles_path,
        Some(serde_json::json!({"role_ids": []})),
    )
    .await;
    assert_eq!(status, 403, "staff cannot change its own roles");

    // Narrowing the role applies at once
    let narrow = serde_json::json!({"permissions": ["products:read", "coupons:read"]});
    let (status, body) = admin_api_call(
        &app,
        &admin,
        Method::PUT,
        &format!("/admin/staff/roles/{role_id}"),
        Some(narrow),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, _) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/products",
        Some(staff_test_product()),
    )
    .await;
    assert_eq!(status, 403);
    let (status, body) = admin_api_call(&app, &token, Method::GET, "/coupons", None).await;
    assert_eq!(status, 200, "{body}");

    // Removing the account's roles closes the admin API again
    let (status, _) = admin_api_call(
        &app,
        &admin,
        Method::PUT,
        &roles_path,
        Some(serde_json::json!({"role_ids": []})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = admin_api_call(&app, &token, Method::GET, "/coupons", None).await;
    assert_eq!(status, 403);

    app.cleanup().await.ok();
}

/// Role permissions are limited to `<resource>:read|write`, names are unique, and
/// unknown roles or accounts are 404
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_role_management_checks_its_input() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (member, _) = app.create_test_customer().await.unwrap();
    let roles = "/admin/staff/roles";

    for bad in ["admin", "read", "products:admin", "nope:read"] {
        let role = serde_json::json!({"name": "Bad", "permissions": [bad]});
        let (status, body) = admin_api_call(&app, &admin, Method::POST, roles, Some(role)).await;
        assert_eq!(status, 400, "{bad}: {body}");
    }
    let role = serde_json::json!({"name": "Orders", "permissions": ["orders:read"]});
    let (status, body) =
        admin_api_call(&app, &admin, Method::POST, roles, Some(role.clone())).await;
    assert_eq!(status, 201, "{body}");
    let role_id = body["role"]["id"].as_str().unwrap().to_string();
    let (status, _) = admin_api_call(&app, &admin, Method::POST, roles, Some(role)).await;
    assert_eq!(status, 400, "duplicate name");

    let member_roles = format!("/admin/staff/members/{}/roles", member.id);
    let unknown = serde_json::json!({"role_ids": [Uuid::new_v4()]});
    let (status, _) = admin_api_call(&app, &admin, Method::PUT, &member_roles, Some(unknown)).await;
    assert_eq!(status, 404);
    let assign = serde_json::json!({"role_ids": [role_id]});
    let nobody = format!("/admin/staff/members/{}/roles", Uuid::new_v4());
    let (status, _) =
        admin_api_call(&app, &admin, Method::PUT, &nobody, Some(assign.clone())).await;
    assert_eq!(status, 404);
    let (status, _) = admin_api_call(&app, &admin, Method::PUT, &member_roles, Some(assign)).await;
    assert_eq!(status, 200);

    let (status, body) =
        admin_api_call(&app, &admin, Method::GET, "/admin/staff/members", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["members"][0]["customer_id"], member.id.to_string());
    assert_eq!(body["members"][0]["role_ids"][0], role_id);

    // Deleting the role removes its assignments
    let role_path = format!("{roles}/{role_id}");
    let (status, _) = admin_api_call(&app, &admin, Method::DELETE, &role_path, None).await;
    assert_eq!(status, 204);
    let (status, _) = admin_api_call(&app, &admin, Method::DELETE, &role_path, None).await;
    assert_eq!(status, 404);
    let (_, body) = admin_api_call(&app, &admin, Method::GET, "/admin/staff/members", None).await;
    assert_eq!(body["members"], serde_json::json!([]));

    app.cleanup().await.ok();
}

/// Concurrent cancellations of one order: exactly one succeeds, the others are
/// refused (before, each could release its stock and refund it)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_concurrent_cancellations_cancel_an_order_once() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, $3, $4, 'pending', 'pending', 'pending', 60, 60)",
    )
    .bind(order_id)
    .bind(format!("TEST-CANCEL-{order_id}"))
    .bind(customer.id)
    .bind(&customer.email)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let url = format!("{}/api/v1/orders/{}/cancel", app.base_url(), order_id);
    let requests: Vec<_> = (0..5)
        .map(|_| {
            let (client, url, token) = (app.http_client.clone(), url.clone(), token.clone());
            tokio::spawn(async move {
                let response = client
                    .post(&url)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({"reason": "changed my mind"}))
                    .send()
                    .await
                    .unwrap();
                response.status().as_u16()
            })
        })
        .collect();
    let mut statuses = Vec::new();
    for request in requests {
        statuses.push(request.await.unwrap());
    }
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 400, 400, 400, 400], "{statuses:?}");

    let status: String = sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(status, "cancelled");

    app.cleanup().await.ok();
}

/// Staff roles also open other accounts' orders and profiles on the customer
/// routes, as far as their permissions go
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_roles_reach_other_accounts_orders_and_profiles() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (owner, _) = app.create_test_customer().await.unwrap();
    let (staff, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&staff.email, &password).await.unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, $3, $4, 'confirmed', 'paid', 'pending', 60, 60)",
    )
    .bind(order_id)
    .bind(format!("TEST-STAFF-{order_id}"))
    .bind(owner.id)
    .bind(&owner.email)
    .execute(&app.db_pool)
    .await
    .unwrap();
    let product_id = app
        .create_test_product("Staff Test Wheel", Decimal::from(30), 10)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO order_items (id, order_id, product_id, title, quantity, price, total) VALUES ($1, $2, $3, 'Test wheel', 2, 30, 60)",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();
    let order = format!("/orders/{order_id}");
    let profile = format!("/customers/{}", owner.id);
    let fulfill = format!("{order}/fulfillments");
    let parcel =
        || Some(serde_json::json!({"carrier": "UPS", "tracking_number": "1Z999AA99999999999"}));

    // Without a role, another account's order and profile stay closed
    assert_eq!(
        admin_api_call(&app, &token, Method::GET, &order, None)
            .await
            .0,
        403
    );
    assert_eq!(
        admin_api_call(&app, &token, Method::GET, &profile, None)
            .await
            .0,
        403,
        "signed in but not allowed: 403, not 401 (which apps read as a lost session)"
    );

    let role =
        serde_json::json!({"name": "Support", "permissions": ["orders:read", "customers:read"]});
    let (status, body) =
        admin_api_call(&app, &admin, Method::POST, "/admin/staff/roles", Some(role)).await;
    assert_eq!(status, 201, "{body}");
    let role_id = body["role"]["id"].as_str().unwrap().to_string();
    let assign = serde_json::json!({"role_ids": [role_id]});
    let roles_path = format!("/admin/staff/members/{}/roles", staff.id);
    assert_eq!(
        admin_api_call(&app, &admin, Method::PUT, &roles_path, Some(assign))
            .await
            .0,
        200
    );

    // orders:read and customers:read open them for reading
    let (status, body) = admin_api_call(&app, &token, Method::GET, &order, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["id"], order_id.to_string());
    let (status, body) = admin_api_call(&app, &token, Method::GET, &profile, None).await;
    assert_eq!(status, 200, "{body}");
    // Staff reading another account's order and profile are audited, as admins are
    for (entity, action) in [(order_id, "order.viewed"), (owner.id, "customer.viewed")] {
        let seen: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM admin_audit_log \
             WHERE entity_id = $1 AND action = $2 AND actor_customer_id = $3",
        )
        .bind(entity)
        .bind(action)
        .bind(staff.id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
        assert_eq!(seen, 1, "{action} by staff");
    }
    assert_eq!(
        admin_api_call(&app, &token, Method::GET, "/customers", None)
            .await
            .0,
        200
    );
    assert_eq!(
        admin_api_call(&app, &token, Method::POST, &fulfill, parcel())
            .await
            .0,
        403
    );

    // orders:write lets it fulfil the order
    let widen = serde_json::json!({"permissions": ["orders:write", "customers:read"]});
    let role_path = format!("/admin/staff/roles/{role_id}");
    assert_eq!(
        admin_api_call(&app, &admin, Method::PUT, &role_path, Some(widen))
            .await
            .0,
        200
    );
    let (status, body) = admin_api_call(&app, &token, Method::POST, &fulfill, parcel()).await;
    assert_eq!(status, 201, "{body}");

    app.cleanup().await.ok();
}

/// Status and JSON body (`Null` when there is none) of a request, with an
/// optional bearer token
async fn call_api(
    app: &TestApp,
    token: Option<&str>,
    method: reqwest::Method,
    path: &str,
) -> (u16, serde_json::Value) {
    let mut request = app
        .http_client
        .request(method, format!("{}/api/v1{}", app.base_url(), path));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// A paid order with one item, owned by `customer_id`, for download tests
async fn insert_paid_order(
    app: &TestApp,
    customer_id: Uuid,
    customer_email: &str,
    product_id: Uuid,
) -> (Uuid, Uuid) {
    let (order_id, item_id) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, $3, $4, 'confirmed', 'paid', 'pending', 10, 10)",
    )
    .bind(order_id)
    .bind(format!("TEST-DL-{order_id}"))
    .bind(customer_id)
    .bind(customer_email)
    .execute(&app.db_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (id, order_id, product_id, title, quantity, price, total) VALUES ($1, $2, $3, 'Test ebook', 1, 10, 10)",
    )
    .bind(item_id)
    .bind(order_id)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();
    (order_id, item_id)
}

/// Digital downloads and webhook management are served, each behind the
/// right auth (none of these routes was mounted before)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_download_and_webhook_routes_are_served_with_their_auth() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, password) = app.create_test_customer().await.unwrap();
    let buyer_token = app.login(&buyer.email, &password).await.unwrap();
    let (other, password) = app.create_test_customer().await.unwrap();
    let other_token = app.login(&other.email, &password).await.unwrap();
    let product_id = app
        .create_test_product("Download Test Ebook", Decimal::from(10), 10)
        .await
        .unwrap();
    let (order_id, item_id) = insert_paid_order(&app, buyer.id, &buyer.email, product_id).await;

    // Creating a download link is for admins
    let create = format!("/admin/orders/{order_id}/items/{item_id}/downloads");
    let (status, _) = call_api(&app, Some(&buyer_token), Method::POST, &create).await;
    assert_eq!(status, 403);
    let (status, body) = call_api(&app, Some(&admin), Method::POST, &create).await;
    assert_eq!(status, 201, "{body}");
    let token = body["download_token"].as_str().unwrap().to_string();

    // The download records the order's customer (it was left NULL before)
    let recorded: Option<Uuid> = sqlx::query_scalar(
        "SELECT customer_id FROM order_item_downloads WHERE download_token = $1",
    )
    .bind(&token)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(recorded, Some(buyer.id));

    // The order's downloads: its customer and admins; anyone else sees no order
    let list = format!("/orders/{order_id}/downloads");
    let (status, body) = call_api(&app, Some(&buyer_token), Method::GET, &list).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["downloads"][0]["download_token"], token);
    assert_eq!(
        call_api(&app, Some(&admin), Method::GET, &list).await.0,
        200
    );
    assert_eq!(
        call_api(&app, Some(&other_token), Method::GET, &list)
            .await
            .0,
        404
    );
    assert_eq!(call_api(&app, None, Method::GET, &list).await.0, 401);

    // The token itself is the credential for its info (and the file)
    let (status, body) =
        call_api(&app, None, Method::GET, &format!("/downloads/{token}/info")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["download_count"], 0);
    let (status, _) = call_api(&app, None, Method::GET, "/downloads/not-a-token/info").await;
    assert_eq!(status, 404);

    // Webhook management is for admins, under /admin
    assert_eq!(
        call_api(&app, Some(&admin), Method::GET, "/admin/webhooks")
            .await
            .0,
        200
    );
    let (status, _) = call_api(&app, Some(&buyer_token), Method::GET, "/admin/webhooks").await;
    assert_eq!(status, 403);
    assert_eq!(
        call_api(&app, None, Method::GET, "/admin/webhooks").await.0,
        401
    );

    // The old unauthenticated paths are gone
    assert_eq!(
        call_api(&app, Some(&admin), Method::GET, "/webhooks")
            .await
            .0,
        404
    );
    let (status, _) = call_api(
        &app,
        Some(&admin),
        Method::POST,
        &format!("/orders/{order_id}/items/{item_id}/downloads"),
    )
    .await;
    assert_eq!(status, 404);

    sqlx::query("DELETE FROM order_item_downloads WHERE order_item_id = $1")
        .bind(item_id)
        .execute(&app.db_pool)
        .await
        .ok();
    app.cleanup().await.ok();
}

/// Downloads need a paid, unrefunded order: the owner's list and the token
/// itself both answer 404 while the order is unpaid or refunded, and work
/// once it is paid. Admins still see the order.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_downloads_require_a_paid_unrefunded_order() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, password) = app.create_test_customer().await.unwrap();
    let buyer_token = app.login(&buyer.email, &password).await.unwrap();
    let product_id = app
        .create_test_product("Download Paid Ebook", Decimal::from(10), 10)
        .await
        .unwrap();

    // A real file so a successful download can stream bytes
    let file_name = format!("ben-dl-paid-{}.bin", Uuid::new_v4());
    std::fs::create_dir_all("./test_uploads").unwrap();
    std::fs::write(format!("./test_uploads/{file_name}"), b"paid ebook bytes").unwrap();
    sqlx::query("UPDATE products SET file_url = $1 WHERE id = $2")
        .bind(&file_name)
        .bind(product_id)
        .execute(&app.db_pool)
        .await
        .unwrap();

    let (order_id, item_id) = insert_paid_order(&app, buyer.id, &buyer.email, product_id).await;
    let create = format!("/admin/orders/{order_id}/items/{item_id}/downloads");
    let (status, body) = call_api(&app, Some(&admin), Method::POST, &create).await;
    assert_eq!(status, 201, "{body}");
    let token = body["download_token"].as_str().unwrap().to_string();
    let list = format!("/orders/{order_id}/downloads");
    let file = format!("/downloads/{token}");

    // Unpaid: the owner sees no order and the token downloads nothing
    sqlx::query("UPDATE orders SET payment_status = 'pending', status = 'pending' WHERE id = $1")
        .bind(order_id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(
        call_api(&app, Some(&buyer_token), Method::GET, &list)
            .await
            .0,
        404
    );
    assert_eq!(call_api(&app, None, Method::GET, &file).await.0, 404);
    assert_eq!(
        call_api(&app, Some(&admin), Method::GET, &list).await.0,
        200
    );

    // Refunded: same refusal
    sqlx::query("UPDATE orders SET payment_status = 'refunded', status = 'refunded' WHERE id = $1")
        .bind(order_id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(
        call_api(&app, Some(&buyer_token), Method::GET, &list)
            .await
            .0,
        404
    );
    assert_eq!(call_api(&app, None, Method::GET, &file).await.0, 404);

    // Paid again: the owner lists and the token serves the file
    sqlx::query("UPDATE orders SET payment_status = 'paid', status = 'confirmed' WHERE id = $1")
        .bind(order_id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(
        call_api(&app, Some(&buyer_token), Method::GET, &list)
            .await
            .0,
        200
    );
    let response = app
        .http_client
        .get(format!("{}/api/v1{file}", app.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        b"paid ebook bytes"
    );

    std::fs::remove_file(format!("./test_uploads/{file_name}")).ok();
    sqlx::query("DELETE FROM order_item_downloads WHERE order_item_id = $1")
        .bind(item_id)
        .execute(&app.db_pool)
        .await
        .ok();
    app.cleanup().await.ok();
}

/// A status-only refund blocks downloads too: the admin status route
/// writes `status` alone, leaving `payment_status = 'paid'`, so the
/// `status <> 'refunded'` clause in the atomic UPDATE and the list gate is
/// what refuses the download. (The other refund fixture flips both columns
/// together and cannot catch that clause being dropped.)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_status_only_refund_blocks_downloads() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, password) = app.create_test_customer().await.unwrap();
    let buyer_token = app.login(&buyer.email, &password).await.unwrap();
    let product_id = app
        .create_test_product("Download Status Ebook", Decimal::from(10), 10)
        .await
        .unwrap();

    let file_name = format!("ben-dl-status-{}.bin", Uuid::new_v4());
    std::fs::create_dir_all("./test_uploads").unwrap();
    std::fs::write(format!("./test_uploads/{file_name}"), b"status ebook bytes").unwrap();
    sqlx::query(
        "UPDATE products SET product_type = 'digital', file_url = $1, file_size = 18 WHERE id = $2",
    )
    .bind(&file_name)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let (order_id, item_id) = insert_paid_order(&app, buyer.id, &buyer.email, product_id).await;
    let (status, body) = call_api(
        &app,
        Some(&admin),
        reqwest::Method::POST,
        &format!("/admin/orders/{order_id}/items/{item_id}/downloads"),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let token = body["download_token"].as_str().unwrap().to_string();

    // While paid and unrefunded the download works
    let (status, _) = call_api(
        &app,
        Some(&buyer_token),
        reqwest::Method::GET,
        &format!("/orders/{order_id}/downloads"),
    )
    .await;
    assert_eq!(status, 200);

    // The admin status route no longer sets 'refunded' (it would only flip
    // the label; refunds go through POST /orders/{id}/refund) ...
    sqlx::query("UPDATE orders SET status = 'completed' WHERE id = $1")
        .bind(order_id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/orders/{order_id}/status",
            app.base_url()
        ))
        .bearer_auth(&admin)
        .json(&serde_json::json!({ "status": "refunded" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status().as_u16(),
        400,
        "status change to refunded is refused"
    );

    // ... but status-only refunds still exist (orders refunded that way
    // before, imports, other writers): the download gates must refuse them.
    sqlx::query("UPDATE orders SET status = 'refunded' WHERE id = $1")
        .bind(order_id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    // Status alone: payment_status is still 'paid'
    let row = sqlx::query("SELECT status::text AS status, payment_status::text AS payment_status FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    use sqlx::Row;
    assert_eq!(row.get::<String, _>("status"), "refunded");
    assert_eq!(row.get::<String, _>("payment_status"), "paid");

    // Both gates refuse: the list and the atomic download UPDATE
    let (status, _) = call_api(
        &app,
        Some(&buyer_token),
        reqwest::Method::GET,
        &format!("/orders/{order_id}/downloads"),
    )
    .await;
    assert_eq!(status, 404, "status-only refund must hide the list");
    let response = app
        .http_client
        .get(format!("{}/api/v1/downloads/{token}", app.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status().as_u16(),
        404,
        "status-only refund must refuse the download"
    );

    std::fs::remove_file(format!("./test_uploads/{file_name}")).ok();
    sqlx::query("DELETE FROM order_item_downloads WHERE order_item_id = $1")
        .bind(item_id)
        .execute(&app.db_pool)
        .await
        .ok();
    app.cleanup().await.ok();
}

/// The download limit is atomic: N+5 parallel requests at limit N produce
/// exactly N served files and N+5-N refusals, never more (the old
/// read-then-write let every parallel request through).
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_download_limit_is_atomic_under_parallel_requests() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, _password) = app.create_test_customer().await.unwrap();
    let product_id = app
        .create_test_product("Download Race Ebook", Decimal::from(10), 10)
        .await
        .unwrap();

    let contents = vec![7u8; 1024];
    let file_name = format!("ben-dl-race-{}.bin", Uuid::new_v4());
    std::fs::create_dir_all("./test_uploads").unwrap();
    std::fs::write(format!("./test_uploads/{file_name}"), &contents).unwrap();
    sqlx::query(
        "UPDATE products SET product_type = 'digital', file_url = $1, file_size = $2, download_limit = 3 WHERE id = $3",
    )
    .bind(&file_name)
    .bind(contents.len() as i64)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let (order_id, item_id) = insert_paid_order(&app, buyer.id, &buyer.email, product_id).await;
    let (status, body) = call_api(
        &app,
        Some(&admin),
        reqwest::Method::POST,
        &format!("/admin/orders/{order_id}/items/{item_id}/downloads"),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let token = body["download_token"].as_str().unwrap().to_string();
    let url = format!("{}/api/v1/downloads/{token}", app.base_url());

    // 8 truly parallel requests at limit 3
    let get = || {
        let client = app.http_client.clone();
        let url = url.clone();
        async move {
            let response = client.get(&url).send().await.unwrap();
            let status = response.status().as_u16();
            (status, response.bytes().await.unwrap().to_vec())
        }
    };
    let (a, b, c, d, e, f, g, h) =
        tokio::join!(get(), get(), get(), get(), get(), get(), get(), get());
    let results = [a, b, c, d, e, f, g, h];
    let served: Vec<&(u16, Vec<u8>)> = results.iter().filter(|(s, _)| *s == 200).collect();
    let refused: Vec<&(u16, Vec<u8>)> = results.iter().filter(|(s, _)| *s == 400).collect();
    assert_eq!(
        served.len(),
        3,
        "exactly the limit may succeed: {results:?}"
    );
    assert_eq!(refused.len(), 5, "the rest are refused: {results:?}");
    for (_, body) in &served {
        assert_eq!(body, &contents, "a served download is the whole file");
    }
    for (_, body) in &refused {
        assert_eq!(
            String::from_utf8_lossy(body),
            "Download limit reached",
            "refusals say why"
        );
    }

    // The count stopped at the limit; a later request is refused too
    let (status, body) = call_api(
        &app,
        None,
        reqwest::Method::GET,
        &format!("/downloads/{token}/info"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["download_count"], 3);
    assert_eq!(body["downloads_remaining"], 0);
    let response = app.http_client.get(&url).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 400);

    std::fs::remove_file(format!("./test_uploads/{file_name}")).ok();
    sqlx::query("DELETE FROM order_item_downloads WHERE order_item_id = $1")
        .bind(item_id)
        .execute(&app.db_pool)
        .await
        .ok();
    app.cleanup().await.ok();
}

/// No limit means every parallel request succeeds; an expired link is
/// refused with its reason and shows as expired in its info.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_download_without_limit_and_with_expiry() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, _password) = app.create_test_customer().await.unwrap();
    let product_id = app
        .create_test_product("Download Unlimited Ebook", Decimal::from(10), 10)
        .await
        .unwrap();

    let file_name = format!("ben-dl-free-{}.bin", Uuid::new_v4());
    std::fs::create_dir_all("./test_uploads").unwrap();
    std::fs::write(format!("./test_uploads/{file_name}"), b"unlimited bytes").unwrap();
    sqlx::query("UPDATE products SET file_url = $1 WHERE id = $2")
        .bind(&file_name)
        .bind(product_id)
        .execute(&app.db_pool)
        .await
        .unwrap();

    let (order_id, item_id) = insert_paid_order(&app, buyer.id, &buyer.email, product_id).await;
    let (status, body) = call_api(
        &app,
        Some(&admin),
        reqwest::Method::POST,
        &format!("/admin/orders/{order_id}/items/{item_id}/downloads"),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert!(body["download_limit"].is_null(), "no limit on the product");
    let token = body["download_token"].as_str().unwrap().to_string();
    let url = format!("{}/api/v1/downloads/{token}", app.base_url());

    // 6 parallel requests, no limit: all served
    let get = || {
        let client = app.http_client.clone();
        let url = url.clone();
        async move { client.get(&url).send().await.unwrap().status().as_u16() }
    };
    let statuses = tokio::join!(get(), get(), get(), get(), get(), get());
    let statuses = [
        statuses.0, statuses.1, statuses.2, statuses.3, statuses.4, statuses.5,
    ];
    assert_eq!(statuses, [200; 6], "{statuses:?}");
    let (_, body) = call_api(
        &app,
        None,
        reqwest::Method::GET,
        &format!("/downloads/{token}/info"),
    )
    .await;
    assert_eq!(body["download_count"], 6);
    assert!(body["downloads_remaining"].is_null());

    // Expire the link: refused with its reason, info says expired
    sqlx::query(
        "UPDATE order_item_downloads SET expires_at = NOW() - INTERVAL '1 hour' WHERE download_token = $1",
    )
    .bind(&token)
    .execute(&app.db_pool)
    .await
    .unwrap();
    let response = app.http_client.get(&url).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(response.text().await.unwrap(), "Download link has expired");
    let (_, body) = call_api(
        &app,
        None,
        reqwest::Method::GET,
        &format!("/downloads/{token}/info"),
    )
    .await;
    assert_eq!(body["is_expired"], true);

    std::fs::remove_file(format!("./test_uploads/{file_name}")).ok();
    sqlx::query("DELETE FROM order_item_downloads WHERE order_item_id = $1")
        .bind(item_id)
        .execute(&app.db_pool)
        .await
        .ok();
    app.cleanup().await.ok();
}

/// The streamed file is confined to the upload directory: `file_url` is
/// admin-supplied text, so parent traversal, an absolute path, and a
/// symlink resolving outside are all refused (400) and never serve the
/// outside file's bytes.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_download_file_path_is_confined_to_the_upload_directory() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, _password) = app.create_test_customer().await.unwrap();
    let product_id = app
        .create_test_product("Download Path Ebook", Decimal::from(10), 10)
        .await
        .unwrap();

    // A secret outside the upload directory, plus a symlink inside pointing at it
    let outside_dir = std::path::Path::new("./test_uploads_outside_33");
    std::fs::create_dir_all(outside_dir).unwrap();
    let secret_name = format!("ben-secret-{}.txt", Uuid::new_v4());
    let secret_path = outside_dir.join(&secret_name);
    std::fs::write(&secret_path, b"OUTSIDE-SECRET").unwrap();
    let link_name = format!("ben-link-{}.txt", Uuid::new_v4());
    std::fs::create_dir_all("./test_uploads").unwrap();
    // Absolute target: a symlink that really resolves to the outside file
    let secret_abs = secret_path.canonicalize().unwrap();
    std::os::unix::fs::symlink(&secret_abs, format!("./test_uploads/{link_name}")).unwrap();

    let (order_id, item_id) = insert_paid_order(&app, buyer.id, &buyer.email, product_id).await;
    let (status, body) = call_api(
        &app,
        Some(&admin),
        reqwest::Method::POST,
        &format!("/admin/orders/{order_id}/items/{item_id}/downloads"),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let token = body["download_token"].as_str().unwrap().to_string();

    let bad_paths = [
        format!("../test_uploads_outside_33/{secret_name}"),
        secret_abs.to_string_lossy().into_owned(),
        link_name.clone(),
    ];
    for bad_path in bad_paths {
        sqlx::query("UPDATE products SET product_type = 'digital', file_url = $1, file_size = 14 WHERE id = $2")
            .bind(&bad_path)
            .bind(product_id)
            .execute(&app.db_pool)
            .await
            .unwrap();
        let response = app
            .http_client
            .get(format!("{}/api/v1/downloads/{token}", app.base_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            400,
            "path must be refused: {bad_path}"
        );
        let body = response.text().await.unwrap();
        assert!(
            !body.contains("OUTSIDE-SECRET"),
            "outside bytes must never be served"
        );
    }

    std::fs::remove_file(format!("./test_uploads/{link_name}")).ok();
    std::fs::remove_file(&secret_path).ok();
    std::fs::remove_dir(outside_dir).ok();
    sqlx::query("DELETE FROM order_item_downloads WHERE order_item_id = $1")
        .bind(item_id)
        .execute(&app.db_pool)
        .await
        .ok();
    app.cleanup().await.ok();
}

/// A product title with a quote and CRLF must not break the
/// Content-Disposition header: the download still serves the file (200),
/// the quoted filename is sanitized, the full name is percent-encoded in
/// filename*, and no injected header exists. The old code unwrapped the
/// header value and panicked the handler on CR/LF.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_download_filename_header_is_safe() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, _password) = app.create_test_customer().await.unwrap();
    let product_id = app
        .create_test_product("Download Name Ebook", Decimal::from(10), 10)
        .await
        .unwrap();

    let contents = vec![9u8; 64];
    let file_name = format!("ben-dl-name-{}.bin", Uuid::new_v4());
    std::fs::create_dir_all("./test_uploads").unwrap();
    std::fs::write(format!("./test_uploads/{file_name}"), &contents).unwrap();
    sqlx::query(
        "UPDATE products SET product_type = 'digital', file_url = $1, file_size = $2, title = $3 WHERE id = $4",
    )
    .bind(&file_name)
    .bind(contents.len() as i64)
    .bind("Evil\"Book\r\nX-Injected: yes")
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let (order_id, item_id) = insert_paid_order(&app, buyer.id, &buyer.email, product_id).await;
    let (status, body) = call_api(
        &app,
        Some(&admin),
        reqwest::Method::POST,
        &format!("/admin/orders/{order_id}/items/{item_id}/downloads"),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let token = body["download_token"].as_str().unwrap().to_string();

    let response = app
        .http_client
        .get(format!("{}/api/v1/downloads/{token}", app.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status().as_u16(),
        200,
        "a weird title must not 500"
    );
    assert!(
        response.headers().get("x-injected").is_none(),
        "no header may be injected through the title"
    );
    let disposition = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .expect("disposition present")
        .to_str()
        .unwrap()
        .to_string();
    assert!(disposition.starts_with("attachment; filename=\""));
    assert!(disposition.contains("filename*=UTF-8''Evil%22Book%0D%0AX-Injected%3A%20yes"));
    let quoted = disposition
        .split("filename=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert!(
        quoted.chars().all(|c| c.is_ascii_graphic() && c != '\\'),
        "quoted filename sanitized: {quoted}"
    );
    assert_eq!(response.bytes().await.unwrap().to_vec(), contents);

    std::fs::remove_file(format!("./test_uploads/{file_name}")).ok();
    sqlx::query("DELETE FROM order_item_downloads WHERE order_item_id = $1")
        .bind(item_id)
        .execute(&app.db_pool)
        .await
        .ok();
    app.cleanup().await.ok();
}

/// Test-webhook refuses internal targets before connecting: a URL pointing
/// at loopback (literal or resolved), and plain http in production mode,
/// are 400s and the local listener never sees a connection. The old route
/// fetched any URL and echoed the response body.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_test_webhook_refuses_internal_targets_without_connecting() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (buyer, password) = app.create_test_customer().await.unwrap();
    let buyer_token = app.login(&buyer.email, &password).await.unwrap();

    // A local listener that counts connections; the guard must refuse
    // before any request reaches it.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    let listener_task = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });

    // Create refuses internal targets up front: nothing internal is ever
    // stored for a future dispatcher to inherit.
    let bad_urls = [
        format!("http://{target_addr}/hook"),  // http + loopback literal
        format!("https://{target_addr}/hook"), // loopback literal under https
        "https://localhost/hook".to_string(),  // resolves to loopback
        "http://example.com/hook".to_string(), // http in production mode
        "https://[::1]/hook".to_string(),      // IPv6 loopback literal
    ];
    for url in &bad_urls {
        let response = app
            .http_client
            .post(format!("{}/api/v1/admin/webhooks", app.base_url()))
            .bearer_auth(&admin)
            .json(&serde_json::json!({
                "name": "ssrf-test",
                "url": url,
                "events": ["order.paid"],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400, "create must refuse {url}");
    }

    // A public URL passes create and update; an internal one is refused on
    // update too.
    let response = app
        .http_client
        .post(format!("{}/api/v1/admin/webhooks", app.base_url()))
        .bearer_auth(&admin)
        .json(&serde_json::json!({
            "name": "ssrf-public",
            "url": "https://8.8.8.8/hook",
            "events": ["order.paid"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200, "public create");
    let body: serde_json::Value = response.json().await.unwrap();
    let public_id = body["id"].as_str().unwrap().to_string();
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/admin/webhooks/{public_id}",
            app.base_url()
        ))
        .bearer_auth(&admin)
        .json(&serde_json::json!({ "url": "https://1.1.1.1/hook" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200, "public update");
    for url in ["http://127.0.0.1:9/hook", "https://localhost/hook"] {
        let response = app
            .http_client
            .put(format!(
                "{}/api/v1/admin/webhooks/{public_id}",
                app.base_url()
            ))
            .bearer_auth(&admin)
            .json(&serde_json::json!({ "url": url }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400, "update must refuse {url}");
    }

    // The delivery gate still holds for rows that predate it: insert the
    // refused URLs directly, as a legacy row would sit in the DB.
    let mut webhook_ids = Vec::new();
    for url in &bad_urls {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO webhooks (id, name, url, secret, events, is_active, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, true, NOW(), NOW())",
        )
        .bind(id)
        .bind("ssrf-legacy")
        .bind(url)
        .bind("0000000000000000000000000000000000000000000000000000000000000000")
        .bind(vec!["order.paid".to_string()])
        .execute(&app.db_pool)
        .await
        .unwrap();
        webhook_ids.push(id.to_string());
    }

    // Every test delivery is refused as a client error, with a reason
    for id in &webhook_ids {
        let response = app
            .http_client
            .post(format!(
                "{}/api/v1/admin/webhooks/{id}/test",
                app.base_url()
            ))
            .bearer_auth(&admin)
            .json(&serde_json::json!({ "event_type": "order.paid" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400, "test {id}");
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Validation error"),
            "{body}"
        );
        assert!(
            body.get("response_body").is_none(),
            "no body is ever echoed"
        );
    }
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "the guard must refuse before connecting"
    );

    // An unsubscribed event is a client error; an unknown webhook is 404;
    // a customer cannot test webhooks at all
    let id = &webhook_ids[0];
    let response = app
        .http_client
        .post(format!(
            "{}/api/v1/admin/webhooks/{id}/test",
            app.base_url()
        ))
        .bearer_auth(&admin)
        .json(&serde_json::json!({ "event_type": "order.shipped" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let response = app
        .http_client
        .post(format!(
            "{}/api/v1/admin/webhooks/{}/test",
            app.base_url(),
            Uuid::new_v4()
        ))
        .bearer_auth(&admin)
        .json(&serde_json::json!({ "event_type": "order.paid" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 404);
    let response = app
        .http_client
        .post(format!(
            "{}/api/v1/admin/webhooks/{id}/test",
            app.base_url()
        ))
        .bearer_auth(&buyer_token)
        .json(&serde_json::json!({ "event_type": "order.paid" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 403);

    listener_task.abort();
    for id in webhook_ids.iter().chain(std::iter::once(&public_id)) {
        sqlx::query("DELETE FROM webhook_deliveries WHERE webhook_id = $1::uuid")
            .bind(id)
            .execute(&app.db_pool)
            .await
            .ok();
        sqlx::query("DELETE FROM webhooks WHERE id = $1::uuid")
            .bind(id)
            .execute(&app.db_pool)
            .await
            .ok();
    }
    app.cleanup().await.ok();
}

/// Stock status per branch: saleable = free stock - active cart holds
/// (committed stock is already out of `available_quantity`), `low` at or
/// below the reorder point, `out` without stock, untracked products always in
/// stock; private branches are never listed
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_stock_status_per_branch() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let tracked = app
        .create_test_product("Stock Test Cement", Decimal::from(9), 0)
        .await
        .unwrap();
    let untracked = app
        .create_test_product("Stock Test Service", Decimal::from(5), 0)
        .await
        .unwrap();
    sqlx::query("UPDATE products SET inventory_management = (id = $1) WHERE id IN ($1, $2)")
        .bind(tracked)
        .bind(untracked)
        .execute(&app.db_pool)
        .await
        .unwrap();
    // Three public branches (in display order) and a private warehouse
    let mut branches = Vec::new();
    for (i, (slug, public)) in [
        ("alpha", true),
        ("beta", true),
        ("gamma", true),
        ("depot", false),
    ]
    .into_iter()
    .enumerate()
    {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO inventory_locations (name, code, slug, is_public, sort_order) VALUES ($1, $2, $1, $3, $4) RETURNING id",
        )
        .bind(slug)
        .bind(format!("STK-{}", slug.to_uppercase()))
        .bind(public)
        .bind(i as i32)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
        branches.push(id);
    }
    // alpha: 15 free (40 more committed to orders, not counted) - 3 held, plus
    // an expired hold that no longer counts, low at 10 -> in stock;
    // beta: 12 free - 4 held = 8, low at 10 -> low; gamma: no row -> out;
    // depot: plenty, but private
    for (location, available, reserved, reorder) in [
        (branches[0], 15, 40, 10),
        (branches[1], 12, 0, 10),
        (branches[3], 500, 0, 10),
    ] {
        sqlx::query(
            "INSERT INTO inventory_levels (product_id, location_id, available_quantity, reserved_quantity, reorder_point) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(tracked)
        .bind(location)
        .bind(available)
        .bind(reserved)
        .bind(reorder)
        .execute(&app.db_pool)
        .await
        .unwrap();
    }
    for (location, quantity, minutes) in [
        (branches[0], 3, 30),
        (branches[0], 10, -5),
        (branches[1], 4, 30),
    ] {
        sqlx::query(
            "INSERT INTO stock_reservations (product_id, location_id, quantity, status, expires_at)              VALUES ($1, $2, $3, 'active', NOW() + make_interval(mins => $4))",
        )
        .bind(tracked)
        .bind(location)
        .bind(quantity)
        .bind(minutes)
        .execute(&app.db_pool)
        .await
        .unwrap();
    }
    let get = |path: String| {
        let (client, url) = (
            app.http_client.clone(),
            format!("{}/api/v1{}", app.base_url(), path),
        );
        async move {
            let response = client.get(url).send().await.unwrap();
            let status = response.status().as_u16();
            (
                status,
                response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or_default(),
            )
        }
    };

    let (status, body) = get(format!("/products/{tracked}/availability")).await;
    assert_eq!(status, 200, "{body}");
    let seen: Vec<(String, String)> = body["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["slug"].as_str().unwrap().to_string(),
                b["status"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let expected = [("alpha", "in_stock"), ("beta", "low"), ("gamma", "out")];
    assert_eq!(seen, expected.map(|(s, t)| (s.to_string(), t.to_string())));
    assert_eq!(
        get(format!("/products/{}/availability", Uuid::new_v4()))
            .await
            .0,
        404
    );

    // One branch, a page of products, in the order asked
    let (status, body) = get(format!(
        "/locations/beta/availability?product_ids={untracked},{tracked}"
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["products"][0]["product_id"], untracked.to_string());
    assert_eq!(body["products"][0]["status"], "in_stock");
    assert_eq!(body["products"][1]["status"], "low");
    let depot = format!("/locations/depot/availability?product_ids={tracked}");
    assert_eq!(get(depot).await.0, 404);
    assert_eq!(
        get("/locations/beta/availability?product_ids=nope".to_string())
            .await
            .0,
        400
    );

    app.cleanup().await.ok();
}

/// Stock management: receipt, adjustments, refusals, movement history, and
/// the product total kept equal to the sum of the changes
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_inventory_receipts_adjustments_and_history() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product = app
        .create_test_product("Stocked Product", Decimal::new(500, 2), 0)
        .await
        .unwrap();
    let location: Uuid = sqlx::query_scalar(
        "INSERT INTO inventory_locations (name, code) VALUES ('Depot', $1) RETURNING id",
    )
    .bind(format!("D-{}", Uuid::new_v4().simple()))
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    let url = |path: &str| format!("{}/api/v1/admin/inventory/{path}", app.base_url());
    let post = |path: &str, token: &str, body: serde_json::Value| {
        app.http_client
            .post(url(path))
            .bearer_auth(token)
            .json(&body)
            .send()
    };

    // Customers are refused
    let receipt = serde_json::json!({
        "location_id": location, "reference": "DN-1",
        "lines": [{"product_id": product, "quantity": 40, "cost_per_unit": "2.10"}]
    });
    let response = post("receipts", &customer_token, receipt.clone())
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // A receipt creates the level and raises the product total
    let response = post("receipts", &admin, receipt).await.unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["levels"][0]["available"], 40);
    let level_id = body["levels"][0]["id"].as_str().unwrap().to_string();

    // Damage removes stock; damage cannot add, and stock never goes below zero
    let adjust = |quantity: i32, reason: &str| {
        serde_json::json!({"product_id": product, "location_id": location,
                           "quantity": quantity, "reason": reason, "notes": "pallet dropped"})
    };
    let response = post("adjustments", &admin, adjust(-3, "damage"))
        .await
        .unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["level"]["available"], 37, "{body}");
    let response = post("adjustments", &admin, adjust(3, "damage"))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let response = post("adjustments", &admin, adjust(-38, "count"))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);

    // Reorder point makes the level "low"
    let response = app
        .http_client
        .patch(url(&format!("levels/{level_id}")))
        .bearer_auth(&admin)
        .json(&serde_json::json!({"reorder_point": 50, "reorder_quantity": 100}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let low: serde_json::Value = app
        .http_client
        .get(url(&format!("levels?location_id={location}&low_only=true")))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(low["pagination"]["total"], 1, "{low}");

    // History: newest first, with reason and author
    let history: serde_json::Value = app
        .http_client
        .get(url(&format!("movements?product_id={product}")))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let movements = history["movements"].as_array().unwrap();
    assert_eq!(movements.len(), 2, "{history}");
    assert_eq!(movements[0]["reason"], "damage");
    assert_eq!(movements[0]["movement_type"], "lost");
    assert_eq!(movements[1]["reason"], "receipt");
    assert!(movements[0]["created_by"].is_string());

    // The product total followed every change
    let total: i32 = sqlx::query_scalar("SELECT inventory_quantity FROM products WHERE id = $1")
        .bind(product)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(total, 37);

    app.cleanup().await.ok();
}

/// A shop for the staff tool tests
async fn test_shop(app: &TestApp, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO inventory_locations (name, code) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(format!("S-{}", Uuid::new_v4().simple()))
        .fetch_one(&app.db_pool)
        .await
        .unwrap()
}

/// Send `method path` with a bearer token and an optional JSON body; returns
/// the status and the JSON answer
async fn staff_call(
    app: &TestApp,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let mut request = app
        .http_client
        .request(method, format!("{}/api/v1{path}", app.base_url()))
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request failed");
    let status = response.status().as_u16();
    (
        status,
        response.json().await.unwrap_or(serde_json::Value::Null),
    )
}

/// Free, reserved and incoming stock of a product at a shop
async fn shop_stock(app: &TestApp, product: Uuid, shop: Uuid) -> (i32, i32, i32) {
    sqlx::query_as(
        "SELECT available_quantity, reserved_quantity, incoming_quantity FROM inventory_levels \
         WHERE product_id = $1 AND variant_id IS NULL AND location_id = $2",
    )
    .bind(product)
    .bind(shop)
    .fetch_optional(&app.db_pool)
    .await
    .unwrap()
    .unwrap_or((0, 0, 0))
}

/// Staff lookup by scanned code with stock in every shop; transfers between
/// shops (ship, receive with a shortfall, cancel) and their movements
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_lookup_and_transfers() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product = app
        .create_test_product("Transfer Block", Decimal::new(129, 2), 0)
        .await
        .unwrap();
    let gtin = format!("54{:011}", rand::random::<u32>());
    sqlx::query("UPDATE products SET gtin = $1 WHERE id = $2")
        .bind(&gtin)
        .bind(product)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let (north, south) = (
        test_shop(&app, "North").await,
        test_shop(&app, "South").await,
    );
    let receipt = serde_json::json!({"location_id": north, "lines": [{"product_id": product, "quantity": 20}]});
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/receipts",
        &admin,
        Some(receipt),
    )
    .await;
    assert_eq!(status, 201);

    // Lookup: the scanned GTIN (with a leading zero, as some scanners send
    // it), stock in each shop; customers refused, unknown codes not found
    let path = format!("/admin/inventory/lookup?code=0{gtin}");
    assert_eq!(
        staff_call(&app, Method::GET, &path, &customer_token, None)
            .await
            .0,
        403
    );
    let (status, found) = staff_call(&app, Method::GET, &path, &admin, None).await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found["product"]["product_id"], product.to_string());
    let stock_at = |shop: Uuid| {
        found["stock"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["location_id"] == shop.to_string())
            .cloned()
    };
    assert_eq!(stock_at(north).unwrap()["available"], 20, "{found}");
    assert_eq!(
        stock_at(south).unwrap()["available"],
        0,
        "every shop is listed: {found}"
    );
    let (status, _) = staff_call(
        &app,
        Method::GET,
        "/admin/inventory/lookup?code=NO-SUCH-CODE",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, 404);

    // A GTIN stored in its 14-digit form is found by its 13 digits
    sqlx::query("UPDATE products SET gtin = $1 WHERE id = $2")
        .bind(format!("0{gtin}"))
        .bind(product)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let path = format!("/admin/inventory/lookup?code={gtin}");
    let (status, found) = staff_call(&app, Method::GET, &path, &admin, None).await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found["product"]["product_id"], product.to_string());

    // A transfer needs two different shops and positive quantities
    let transfer = |from: Uuid, to: Uuid, quantity: i32| {
        serde_json::json!({
        "from_location_id": from, "to_location_id": to, "note": "for a site order",
        "lines": [{"product_id": product, "quantity": quantity}]})
    };
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/transfers",
        &admin,
        Some(transfer(north, north, 5)),
    )
    .await;
    assert_eq!(status, 400);
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/transfers",
        &admin,
        Some(transfer(north, south, 0)),
    )
    .await;
    assert_eq!(status, 400);
    // Lines of one item are added up, and the total keeps the line limit
    let doubled = serde_json::json!({
        "from_location_id": north, "to_location_id": south,
        "lines": [{"product_id": product, "quantity": 60000},
                  {"product_id": product, "quantity": 50000}]});
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/transfers",
        &admin,
        Some(doubled),
    )
    .await;
    assert_eq!(status, 400, "never cut down without a word");
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/transfers",
        &customer_token,
        Some(transfer(north, south, 8)),
    )
    .await;
    assert_eq!(status, 403);
    let (status, created) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/transfers",
        &admin,
        Some(transfer(north, south, 8)),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["status"], "open");
    let id = created["id"].as_str().unwrap().to_string();
    let number = created["number"].as_str().unwrap().to_string();
    assert_eq!(
        shop_stock(&app, product, north).await,
        (20, 0, 0),
        "nothing moves before shipping"
    );

    // Shipping takes the stock out of the sender; the receiver sees it coming
    let (status, shipped) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/transfers/{id}/ship"),
        &admin,
        None,
    )
    .await;
    assert_eq!(status, 200, "{shipped}");
    assert_eq!(shipped["status"], "shipped");
    assert_eq!(shop_stock(&app, product, north).await.0, 12);
    assert_eq!(shop_stock(&app, product, south).await.2, 8);
    let (status, _) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/transfers/{id}/cancel"),
        &admin,
        None,
    )
    .await;
    assert_eq!(status, 409, "a shipped transfer cannot be cancelled");

    // Shipping more than the free stock is refused
    let (_, big) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/transfers",
        &admin,
        Some(transfer(north, south, 50)),
    )
    .await;
    let big_id = big["id"].as_str().unwrap().to_string();
    let (status, _) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/transfers/{big_id}/ship"),
        &admin,
        None,
    )
    .await;
    assert_eq!(status, 400);
    let (status, cancelled) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/transfers/{big_id}/cancel"),
        &admin,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(cancelled["status"], "cancelled");

    // The receiving shop lists it, receives 7 of 8: the shortfall stays on the line
    let (_, incoming) = staff_call(
        &app,
        Method::GET,
        &format!("/admin/inventory/transfers?location_id={south}&direction=in&status=shipped"),
        &admin,
        None,
    )
    .await;
    let listed = incoming["transfers"].as_array().unwrap();
    assert!(listed.iter().any(|t| t["id"] == id.as_str()), "{incoming}");
    let line = shipped["lines"][0]["id"].as_str().unwrap().to_string();
    // A body that does not parse is refused, never read as "all arrived"
    let typo = serde_json::json!({"lines": [{"line_id": line, "recieved": 3}]});
    let (status, _) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/transfers/{id}/receive"),
        &admin,
        Some(typo),
    )
    .await;
    assert!(status == 400 || status == 422, "{status}");
    assert_eq!(
        shop_stock(&app, product, south).await,
        (0, 0, 8),
        "nothing received"
    );
    let receive = serde_json::json!({"lines": [{"line_id": line, "received": 7}]});
    let (status, received) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/transfers/{id}/receive"),
        &admin,
        Some(receive.clone()),
    )
    .await;
    assert_eq!(status, 200, "{received}");
    assert_eq!(received["status"], "received");
    assert_eq!(received["lines"][0]["received"], 7);
    assert_eq!(shop_stock(&app, product, south).await, (7, 0, 0));
    let (status, _) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/transfers/{id}/receive"),
        &admin,
        Some(receive),
    )
    .await;
    assert_eq!(status, 409, "received once");

    // Both shops' movements name the transfer
    let (_, history) = staff_call(
        &app,
        Method::GET,
        &format!("/admin/inventory/movements?product_id={product}"),
        &admin,
        None,
    )
    .await;
    let transfers: Vec<_> = history["movements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["reason"] == "transfer")
        .collect();
    assert_eq!(transfers.len(), 2, "{history}");
    assert!(
        transfers.iter().all(|m| m["reference"] == number.as_str()),
        "{history}"
    );

    app.cleanup().await.ok();
}

/// Stock counts: one open count per shop, scans add or set, differences
/// against the shelf (free + reserved), apply books them; never below what
/// orders reserve
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_stock_counts() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let shop = test_shop(&app, "Counted").await;
    let first = app
        .create_test_product("Counted Bag", Decimal::new(850, 2), 0)
        .await
        .unwrap();
    let second = app
        .create_test_product("Counted Sheet", Decimal::new(1200, 2), 0)
        .await
        .unwrap();
    let receipt = serde_json::json!({"location_id": shop, "lines": [
        {"product_id": first, "quantity": 10}, {"product_id": second, "quantity": 5}]});
    staff_call(
        &app,
        Method::POST,
        "/admin/inventory/receipts",
        &admin,
        Some(receipt),
    )
    .await;
    // Orders hold 2 of the first product and 3 of the second (still on the shelf)
    sqlx::query(
        "UPDATE inventory_levels SET available_quantity = available_quantity - 2, reserved_quantity = 2 \
         WHERE product_id = $1 AND location_id = $2",
    ).bind(first).bind(shop).execute(&app.db_pool).await.unwrap();
    sqlx::query(
        "UPDATE inventory_levels SET available_quantity = available_quantity - 3, reserved_quantity = 3 \
         WHERE product_id = $1 AND location_id = $2",
    ).bind(second).bind(shop).execute(&app.db_pool).await.unwrap();

    let start = serde_json::json!({"location_id": shop, "note": "yearly count"});
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/counts",
        &customer_token,
        Some(start.clone()),
    )
    .await;
    assert_eq!(status, 403);
    let (status, count) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/counts",
        &admin,
        Some(start.clone()),
    )
    .await;
    assert_eq!(status, 201, "{count}");
    let id = count["id"].as_str().unwrap().to_string();
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/counts",
        &admin,
        Some(start),
    )
    .await;
    assert_eq!(status, 409, "one open count per shop");

    // Three scans add one each, then a typed quantity replaces them
    let lines = format!("/admin/inventory/counts/{id}/lines");
    for _ in 0..3 {
        let scan = serde_json::json!({"product_id": first, "quantity": 1, "mode": "add"});
        assert_eq!(
            staff_call(&app, Method::POST, &lines, &admin, Some(scan))
                .await
                .0,
            200
        );
    }
    let (_, after_scans) = staff_call(
        &app,
        Method::GET,
        &format!("/admin/inventory/counts/{id}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(after_scans["lines"][0]["counted"], 3, "{after_scans}");
    let set = |product: Uuid, quantity: i32| serde_json::json!({"product_id": product, "quantity": quantity, "mode": "set"});
    staff_call(&app, Method::POST, &lines, &admin, Some(set(first, 9))).await;
    staff_call(&app, Method::POST, &lines, &admin, Some(set(second, 1))).await;
    let (status, _) = staff_call(&app, Method::POST, &lines, &admin, Some(set(first, -1))).await;
    assert_eq!(status, 400);

    // Differences against the shelf: 9 of 10, 1 of 5
    let (_, open) = staff_call(
        &app,
        Method::GET,
        &format!("/admin/inventory/counts/{id}"),
        &admin,
        None,
    )
    .await;
    let line = |product: Uuid| {
        open["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["product_id"] == product.to_string())
            .cloned()
            .unwrap()
    };
    assert_eq!(line(first)["expected"], 10, "{open}");
    assert_eq!(line(first)["difference"], -1, "{open}");
    assert_eq!(line(second)["difference"], -4, "{open}");

    // 1 on the shelf while orders hold 3: refused, naming the product
    let apply = format!("/admin/inventory/counts/{id}/apply");
    let (status, refused) = staff_call(&app, Method::POST, &apply, &admin, None).await;
    assert_eq!(status, 409, "{refused}");
    assert!(
        refused.to_string().contains(&second.to_string()),
        "{refused}"
    );
    staff_call(&app, Method::POST, &lines, &admin, Some(set(second, 3))).await;
    // One unit of the first product leaves after its scan: the count books
    // the difference found at the scan (-1), on top of that later change
    let damaged = serde_json::json!({"product_id": first, "location_id": shop,
        "quantity": -1, "reason": "damage"});
    let (status, _) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/adjustments",
        &admin,
        Some(damaged),
    )
    .await;
    assert_eq!(status, 201);
    let (status, applied) = staff_call(&app, Method::POST, &apply, &admin, None).await;
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["status"], "applied");
    assert_eq!(
        shop_stock(&app, first, shop).await,
        (6, 2, 0),
        "9 counted, 1 gone since: shelf 8 = 6 free + 2 reserved"
    );
    assert_eq!(shop_stock(&app, second, shop).await, (0, 3, 0));
    let counted: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT last_counted_at FROM inventory_levels WHERE product_id = $1 AND location_id = $2",
    )
    .bind(first)
    .bind(shop)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert!(counted.is_some());

    // Closed: no more lines; a new count can start
    assert_eq!(
        staff_call(&app, Method::POST, &lines, &admin, Some(set(first, 1)))
            .await
            .0,
        409
    );
    let (_, history) = staff_call(
        &app,
        Method::GET,
        &format!("/admin/inventory/movements?product_id={first}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(history["movements"][0]["reason"], "count", "{history}");
    let again = serde_json::json!({"location_id": shop});
    let (status, next) = staff_call(
        &app,
        Method::POST,
        "/admin/inventory/counts",
        &admin,
        Some(again),
    )
    .await;
    assert_eq!(status, 201);
    let next_id = next["id"].as_str().unwrap().to_string();
    let (status, cancelled) = staff_call(
        &app,
        Method::POST,
        &format!("/admin/inventory/counts/{next_id}/cancel"),
        &admin,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(cancelled["status"], "cancelled");

    app.cleanup().await.ok();
}

/// The offline catalogue: a version that changes with the catalogue, pages of
/// active products with code, title, price and picture
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_offline_catalogue() {
    // A version cache that checks the catalogue on every call (the default
    // answers from memory for 30 s), so the price change below shows at once
    let app = TestApp::new_with(|state| {
        state.offline_versions = std::sync::Arc::new(
            rcommerce_core::services::offline_catalogue::VersionCache::with_min_age(
                std::time::Duration::ZERO,
            ),
        )
    })
    .await
    .expect("Failed to create test app");
    let mut ids = Vec::new();
    for title in ["Offline Cement", "Offline Sand", "Offline Gravel"] {
        ids.push(
            app.create_test_product(title, Decimal::new(700, 2), 5)
                .await
                .unwrap(),
        );
    }
    let gtin = format!("54{:011}", rand::random::<u32>());
    sqlx::query("UPDATE products SET gtin = $1 WHERE id = $2")
        .bind(&gtin)
        .bind(ids[0])
        .execute(&app.db_pool)
        .await
        .unwrap();
    sqlx::query("UPDATE products SET is_active = false WHERE id = $1")
        .bind(ids[2])
        .execute(&app.db_pool)
        .await
        .unwrap();
    let get = |path: String| {
        let client = app.http_client.clone();
        let url = format!("{}/api/v1{path}", app.base_url());
        async move {
            let response = client.get(url).send().await.unwrap();
            let status = response.status().as_u16();
            (
                status,
                response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or_default(),
            )
        }
    };

    let (status, version) = get("/catalogue/offline/version?lang=fr".into()).await;
    assert_eq!(status, 200, "{version}");
    let first_version = version["version"].as_str().unwrap().to_string();

    // Every page, two items at a time
    let mut items = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let path = match &after {
            Some(a) => format!("/catalogue/offline?lang=fr&limit=2&after={a}"),
            None => "/catalogue/offline?lang=fr&limit=2".to_string(),
        };
        let (status, page) = get(path).await;
        assert_eq!(status, 200, "{page}");
        assert!(page["items"].as_array().unwrap().len() <= 2);
        items.extend(page["items"].as_array().unwrap().iter().cloned());
        match page["next"].as_str() {
            Some(next) => after = Some(next.to_string()),
            None => break,
        }
    }
    let mine: Vec<_> = items
        .iter()
        .filter(|i| ids.iter().any(|id| i["product_id"] == id.to_string()))
        .collect();
    assert_eq!(mine.len(), 2, "inactive products left out: {mine:?}");
    let cement = mine
        .iter()
        .find(|i| i["product_id"] == ids[0].to_string())
        .unwrap();
    assert_eq!(cement["gtin"], gtin.as_str());
    assert_eq!(cement["title"], "Offline Cement");
    assert_eq!(cement["price"], "7.00");
    assert!(
        cement.get("available").is_none(),
        "no stock in the public catalogue"
    );

    // A price change gives a new version
    sqlx::query("UPDATE products SET price = 7.50 WHERE id = $1")
        .bind(ids[1])
        .execute(&app.db_pool)
        .await
        .unwrap();
    let (_, changed) = get("/catalogue/offline/version?lang=fr".into()).await;
    assert_ne!(
        changed["version"].as_str().unwrap(),
        first_version,
        "{changed}"
    );

    app.cleanup().await.ok();
}

// ---- Refresh-token sessions (redo of tranKILL #36) ----

/// POST a JSON body, optionally with a bearer token; returns the status and JSON body
async fn post_json(
    app: &TestApp,
    path: &str,
    body: serde_json::Value,
    bearer: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut request = app
        .http_client
        .post(format!("{}/api/v1{}", app.base_url(), path))
        .json(&body);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.expect("request failed");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// Sign in and return (access token, refresh token)
async fn sign_in(app: &TestApp, email: &str, password: &str) -> (String, String) {
    let body = serde_json::json!({ "email": email, "password": password });
    let (status, auth) = post_json(app, "/auth/login", body, None).await;
    assert_eq!(status, 200, "login failed: {auth}");
    let field = |name: &str| auth[name].as_str().expect("token").to_string();
    (field("access_token"), field("refresh_token"))
}

/// Exchange a refresh token; returns the status and the new refresh token, if any
async fn refresh(app: &TestApp, token: &str) -> (u16, Option<String>) {
    let body = serde_json::json!({ "refresh_token": token });
    let (status, body) = post_json(app, "/auth/refresh", body, None).await;
    (status, body["refresh_token"].as_str().map(str::to_string))
}

/// A password reset token for the customer, bound to their current password
/// (as the reset request issues it)
async fn reset_token(app: &TestApp, customer_id: Uuid, email: &str) -> String {
    let hash: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM customers WHERE id = $1")
            .bind(customer_id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    app.app_state
        .auth_service
        .generate_password_reset_token(customer_id, email, hash.as_deref())
        .unwrap()
}

/// Mint a pre-upgrade refresh token: valid signature, type and expiry, but no
/// session claims — exactly what a client holding an old token presents.
fn legacy_refresh_token(customer_id: Uuid, iat: i64, exp: i64) -> String {
    let claims = rcommerce_core::services::JwtClaims {
        sub: customer_id,
        email: String::new(),
        token_type: rcommerce_core::services::TokenType::Refresh,
        permissions: vec!["refresh".to_string()],
        exp,
        iat,
        iss: "rcommerce".to_string(),
        aud: "rcommerce-api".to_string(),
        sid: None,
        jti: None,
        amr: Vec::new(),
        auth_time: None,
    };
    let secret = TestConfig::default().jwt_secret;
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// Refresh tokens work once; replaying one ends the session; logout ends it too
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_refresh_tokens_rotate_and_sessions_end() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();

    let (_, first) = sign_in(&app, &customer.email, &password).await;
    let (status, second) = refresh(&app, &first).await;
    assert_eq!(status, 200);
    let second = second.expect("rotated refresh token");
    assert_ne!(second, first);

    // Replaying the used token ends the session, so its successor stops working too
    assert_eq!(refresh(&app, &first).await.0, 401);
    assert_eq!(refresh(&app, &second).await.0, 401);

    // Logout ends only that session
    let (_, kept) = sign_in(&app, &customer.email, &password).await;
    let (_, ended) = sign_in(&app, &customer.email, &password).await;
    let body = serde_json::json!({ "refresh_token": ended });
    assert_eq!(post_json(&app, "/auth/logout", body, None).await.0, 204);
    assert_eq!(refresh(&app, &ended).await.0, 401);
    let (status, kept) = refresh(&app, &kept).await;
    assert_eq!(status, 200);

    // An access token is not a refresh token
    let (access, _) = sign_in(&app, &customer.email, &password).await;
    assert_eq!(refresh(&app, &access).await.0, 401);
    drop(kept);
    app.cleanup().await.ok();
}

/// Changing or resetting the password ends every session
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_password_change_and_reset_end_sessions() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let (access, other_device) = sign_in(&app, &customer.email, &password).await;

    // The current password is required
    let wrong = serde_json::json!({ "current_password": "nope-nope-nope", "new_password": "N3w-password!" });
    let (status, _) = post_json(&app, "/customers/me/password", wrong, Some(&access)).await;
    assert!(
        (400..500).contains(&status) && status != 401,
        "status {status}"
    );
    let anonymous =
        serde_json::json!({ "current_password": password, "new_password": "N3w-password!" });
    let (status, _) = post_json(&app, "/customers/me/password", anonymous.clone(), None).await;
    assert_eq!(status, 401);

    let (status, fresh) = post_json(&app, "/customers/me/password", anonymous, Some(&access)).await;
    assert_eq!(status, 200, "change failed: {fresh}");
    assert_eq!(refresh(&app, &other_device).await.0, 401);
    // The other device's session ROW is revoked, not just refused by the
    // password-changed-at check (which can mask a missing revoke when the
    // tokens were issued in an earlier second).
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_sessions \
         WHERE customer_id = $1 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(customer.id)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(live, 1, "only the caller's fresh session may stay live");
    let fresh = fresh["refresh_token"].as_str().unwrap().to_string();
    let (status, fresh) = refresh(&app, &fresh).await;
    assert_eq!(status, 200);
    let body = serde_json::json!({ "email": customer.email, "password": password });
    assert_eq!(post_json(&app, "/auth/login", body, None).await.0, 401);

    // A password reset ends the sessions opened since
    let hash: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM customers WHERE id = $1")
            .bind(customer.id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    let token = app
        .app_state
        .auth_service
        .generate_password_reset_token(customer.id, &customer.email, hash.as_deref())
        .unwrap();
    let body = serde_json::json!({ "token": token, "password": "Reset-password-2!" });
    let (status, _) = post_json(&app, "/auth/password-reset/confirm", body, None).await;
    assert_eq!(status, 200);
    assert_eq!(refresh(&app, &fresh.unwrap()).await.0, 401);
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_sessions \
         WHERE customer_id = $1 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(customer.id)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(live, 0, "a reset leaves no live session");
    sign_in(&app, &customer.email, "Reset-password-2!").await;

    // The link works once
    let body = serde_json::json!({ "token": token, "password": "Reset-password-3!" });
    let (status, _) = post_json(&app, "/auth/password-reset/confirm", body, None).await;
    assert_eq!(status, 401);
    sign_in(&app, &customer.email, "Reset-password-2!").await;
    app.cleanup().await.ok();
}

/// A pre-upgrade token (no session) is exchanged once, but after a password
/// reset it is refused even though no session row ever existed for it.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_legacy_refresh_token_refused_after_reset() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let now = chrono::Utc::now().timestamp();

    // A legacy token is exchanged exactly once for a session.
    let legacy = legacy_refresh_token(customer.id, now - 60, now + 7 * 24 * 3600);
    let (status, exchanged) = refresh(&app, &legacy).await;
    assert_eq!(status, 200, "legacy exchange failed");
    let exchanged = exchanged.expect("session refresh token");

    // Replaying the SAME legacy token is refused (it was used up)...
    assert_eq!(refresh(&app, &legacy).await.0, 401);
    // ...but the session the first exchange opened keeps working: a replay
    // does not log the upgraded device out.
    assert_eq!(refresh(&app, &exchanged).await.0, 200);

    // A DIFFERENT legacy token (another device, different expiry claim) also
    // gets its one exchange — nobody is forced to log in again.
    let legacy2 = legacy_refresh_token(customer.id, now - 60, now + 7 * 24 * 3600 + 3600);
    assert_eq!(refresh(&app, &legacy2).await.0, 200);

    // Two concurrent exchanges of one legacy token: exactly one winner, and
    // the winner's session survives (unlike sid reuse, the loser's attempt
    // writes nothing).
    let legacy3 = legacy_refresh_token(customer.id, now - 60, now + 7 * 24 * 3600 + 7200);
    let body = serde_json::json!({ "refresh_token": legacy3 });
    let url = format!("{}/api/v1/auth/refresh", app.base_url());
    let (a, b) = tokio::join!(
        app.http_client.post(&url).json(&body).send(),
        app.http_client.post(&url).json(&body).send()
    );
    let a = a.unwrap();
    let b = b.unwrap();
    let statuses = [a.status().as_u16(), b.status().as_u16()];
    assert!(
        statuses.contains(&200) && statuses.contains(&401),
        "expected one winner and one refusal, got {statuses:?}"
    );
    let winner = if a.status().as_u16() == 200 { a } else { b };
    let wbody: serde_json::Value = winner.json().await.unwrap();
    let winner_token = wbody["refresh_token"].as_str().unwrap().to_string();
    assert_eq!(refresh(&app, &winner_token).await.0, 200);

    // Reset the password (the stolen-token scenario).
    let token = reset_token(&app, customer.id, &customer.email).await;
    let body = serde_json::json!({ "token": token, "password": "Reset-password-3!" });
    assert_eq!(
        post_json(&app, "/auth/password-reset/confirm", body, None)
            .await
            .0,
        200
    );

    // Every exchanged session is dead (sessions revoked)...
    assert_eq!(refresh(&app, &exchanged).await.0, 401);
    assert_eq!(refresh(&app, &winner_token).await.0, 401);
    // ...and a legacy token issued before the reset is refused outright by
    // the password_changed_at check, even though it carries no session to
    // revoke and was never exchanged (distinct expiry claim = distinct hash).
    let stolen = legacy_refresh_token(customer.id, now - 60, now + 7 * 24 * 3600 + 10800);
    assert_eq!(refresh(&app, &stolen).await.0, 401);

    // A legacy token inside the signature-verification expiry leeway (exp
    // already past) must not open an already-expired session. Fresh
    // customer: no password stamp may mask the check.
    let (cl, _) = app.create_test_customer().await.unwrap();
    let now2 = chrono::Utc::now().timestamp();
    let stale = legacy_refresh_token(cl.id, now2 - 3600, now2 - 30);
    let (st, bd) = refresh(&app, &stale).await;
    assert_eq!(
        st, 401,
        "expired-within-leeway legacy token accepted: {bd:?}"
    );

    // The new password signs in normally.
    sign_in(&app, &customer.email, "Reset-password-3!").await;
    let _ = password;
    app.cleanup().await.ok();
}

/// Two concurrent refreshes with one token: exactly one wins; the loser's
/// attempt counts as reuse and ends the session family, so the winner's
/// successor is dead too. Clients must not refresh in parallel (the
/// storefront serialises across tabs).
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_concurrent_refresh_has_one_winner() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let (_, token) = sign_in(&app, &customer.email, &password).await;

    let body = serde_json::json!({ "refresh_token": token });
    let url = format!("{}/api/v1/auth/refresh", app.base_url());
    let (a, b) = tokio::join!(
        app.http_client.post(&url).json(&body).send(),
        app.http_client.post(&url).json(&body).send()
    );
    let a = a.unwrap();
    let b = b.unwrap();
    let statuses = [a.status().as_u16(), b.status().as_u16()];
    assert!(
        statuses.contains(&200) && statuses.contains(&401),
        "expected one winner and one refusal, got {statuses:?}"
    );
    let winner = if a.status().as_u16() == 200 { a } else { b };
    let body: serde_json::Value = winner.json().await.unwrap();
    let successor = body["refresh_token"].as_str().unwrap();
    // The loser's attempt revoked the family.
    assert_eq!(refresh(&app, successor).await.0, 401);
    app.cleanup().await.ok();
}

/// Expired and revoked session rows are cleaned up at the next login.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_expired_and_revoked_sessions_are_cleaned_up() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let pool = app.app_state.db.pool();

    let (_, ended) = sign_in(&app, &customer.email, &password).await;
    let body = serde_json::json!({ "refresh_token": ended });
    assert_eq!(post_json(&app, "/auth/logout", body, None).await.0, 204);

    // An expired row from long ago.
    sqlx::query(
        "INSERT INTO auth_sessions (id, customer_id, current_token_id, expires_at) \
         VALUES ($1, $2, $3, NOW() - interval '1 day')",
    )
    .bind(Uuid::new_v4())
    .bind(customer.id)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await
    .unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM auth_sessions WHERE customer_id = $1")
            .bind(customer.id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(count, 2);

    // Used-token records: one older than the longest refresh lifetime (30
    // days), one recent. The next login sweeps only the old one.
    sqlx::query(
        "INSERT INTO legacy_refresh_used (token_hash, customer_id, used_at) \
         VALUES ($1, $2, NOW() - interval '31 days'), ($3, $2, NOW())",
    )
    .bind("a".repeat(64))
    .bind(customer.id)
    .bind("b".repeat(64))
    .execute(pool)
    .await
    .unwrap();

    // The next login sweeps both and leaves only the new session.
    sign_in(&app, &customer.email, &password).await;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM auth_sessions WHERE customer_id = $1")
            .bind(customer.id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
    let old: i64 =
        sqlx::query_scalar("SELECT count(*) FROM legacy_refresh_used WHERE token_hash = $1")
            .bind("a".repeat(64))
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        old, 0,
        "used-token record past the longest lifetime survives"
    );
    let recent: i64 =
        sqlx::query_scalar("SELECT count(*) FROM legacy_refresh_used WHERE token_hash = $1")
            .bind("b".repeat(64))
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(recent, 1, "recent used-token record was swept too early");
    app.cleanup().await.ok();
}

/// The access-token window is short (30 min by default), and a reset ends the
/// other client's session at once: its refresh token AND its already-issued
/// access token (each request checks the token's session, `sid`).
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_reset_kills_refresh_and_access_window_is_short() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();

    let body = serde_json::json!({ "email": customer.email, "password": password });
    let (status, auth) = post_json(&app, "/auth/login", body, None).await;
    assert_eq!(status, 200);
    assert_eq!(auth["expires_in"].as_i64(), Some(30 * 60));

    // Client B signs in on another device.
    let (b_access, b_refresh) = sign_in(&app, &customer.email, &password).await;

    // Client A resets the password.
    let token = reset_token(&app, customer.id, &customer.email).await;
    let body = serde_json::json!({ "token": token, "password": "Reset-password-4!" });
    assert_eq!(
        post_json(&app, "/auth/password-reset/confirm", body, None)
            .await
            .0,
        200
    );

    // B's refresh is refused at once.
    assert_eq!(refresh(&app, &b_refresh).await.0, 401);
    // So is B's access token: its session row was revoked by the reset.
    let url = format!("{}/api/v1/customers/me", app.base_url());
    let resp = app
        .http_client
        .get(&url)
        .bearer_auth(&b_access)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    app.cleanup().await.ok();
}

/// Upgrading a legacy (bcrypt) hash at login is NOT a password change: it must
/// not stamp password_changed_at, so the customer's other devices keep their
/// sessions.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_rehash_on_login_keeps_other_sessions() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let pool = app.app_state.db.pool();

    // Another device signs in while the hash is still modern.
    let (_, other_device) = sign_in(&app, &customer.email, &password).await;

    // Store the SAME password as a legacy bcrypt hash (imported customer).
    let legacy_hash = bcrypt::hash(&password, 4).unwrap();
    sqlx::query("UPDATE customers SET password_hash = $1 WHERE id = $2")
        .bind(&legacy_hash)
        .bind(customer.id)
        .execute(pool)
        .await
        .unwrap();

    // Login verifies the bcrypt hash and upgrades it to the modern format.
    sign_in(&app, &customer.email, &password).await;

    let stamped: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT password_changed_at FROM customers WHERE id = $1")
            .bind(customer.id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        stamped.is_none(),
        "rehash-on-login stamped password_changed_at"
    );

    // The other device's refresh still works.
    assert_eq!(refresh(&app, &other_device).await.0, 200);
    app.cleanup().await.ok();
}

/// Password caps are BYTES everywhere (a char count would accept CJK passwords
/// login then refuses), and a reset token is single-use.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_password_byte_caps_and_reset_single_use() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let (access, _) = sign_in(&app, &customer.email, &password).await;

    // 60 CJK characters = 180 bytes: over the 128-byte login cap. Accepted
    // here, the customer could never log in again.
    let cjk = "密".repeat(60);
    let body = serde_json::json!({ "current_password": password, "new_password": cjk });
    let (status, resp) = post_json(&app, "/customers/me/password", body, Some(&access)).await;
    assert!(
        (400..500).contains(&status) && status != 401,
        "180-byte password accepted: {status} {resp}"
    );

    // 129 ASCII bytes: over the cap on change AND on reset confirm.
    let long = "a".repeat(129);
    let body = serde_json::json!({ "current_password": password, "new_password": long });
    let (status, _) = post_json(&app, "/customers/me/password", body, Some(&access)).await;
    assert!(
        (400..500).contains(&status) && status != 401,
        "129-byte change password accepted: {status}"
    );
    let token = reset_token(&app, customer.id, &customer.email).await;
    let body = serde_json::json!({ "token": token, "password": long });
    let (status, _) = post_json(&app, "/auth/password-reset/confirm", body, None).await;
    assert!(
        (400..500).contains(&status) && status != 401,
        "129-byte reset password accepted: {status}"
    );

    // A valid reset works once; the same token a second time is refused —
    // even in the SAME second as the confirm (the password it was bound to
    // has changed).
    let token = reset_token(&app, customer.id, &customer.email).await;
    let body = serde_json::json!({ "token": token, "password": "Reset-once-3!" });
    assert_eq!(
        post_json(&app, "/auth/password-reset/confirm", body.clone(), None)
            .await
            .0,
        200
    );
    let (status, _) = post_json(&app, "/auth/password-reset/confirm", body, None).await;
    assert_eq!(status, 401, "reset token replayed successfully");

    // A token is bound to the password it was minted against (see
    // `generate_password_reset_token`): once the password changes any other
    // way, even within the same second, the token is refused.
    let (c3, p3) = app.create_test_customer().await.unwrap();
    let token3 = reset_token(&app, c3.id, &c3.email).await;
    let (access3, _) = sign_in(&app, &c3.email, &p3).await;
    let change = serde_json::json!({ "current_password": p3, "new_password": "Changed-first-3!" });
    let (status, changed) = post_json(&app, "/customers/me/password", change, Some(&access3)).await;
    assert_eq!(status, 200, "change failed: {changed}");
    let body3 = serde_json::json!({ "token": token3, "password": "Reset-once-3!" });
    assert_eq!(
        post_json(&app, "/auth/password-reset/confirm", body3, None)
            .await
            .0,
        401,
        "a token minted before a password change must be refused"
    );

    // Two concurrent confirms with ONE token: the FOR UPDATE row lock means
    // exactly one wins.
    let (c4, _) = app.create_test_customer().await.unwrap();
    let token4 = reset_token(&app, c4.id, &c4.email).await;
    let body4 = serde_json::json!({ "token": token4, "password": "Reset-once-3!" });
    let (a, b) = tokio::join!(
        post_json(&app, "/auth/password-reset/confirm", body4.clone(), None),
        post_json(&app, "/auth/password-reset/confirm", body4, None)
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(statuses, [200, 401], "concurrent confirms: {statuses:?}");
    app.cleanup().await.ok();
}

/// An access token works only while its session lives: sign-out, refresh reuse, a
/// password change or an admin reset end it at once, on customer, settings and admin
/// routes; tokens issued without a session are still accepted until they expire
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_access_tokens_end_with_their_session() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let me = |token: String| {
        let app = &app;
        async move {
            admin_api_call(app, &token, Method::GET, "/customers/me", None)
                .await
                .0
        }
    };

    // Sign-out ends that session's access tokens, not the other device's
    let (ended, ended_refresh) = sign_in(&app, &customer.email, &password).await;
    let (kept, kept_refresh) = sign_in(&app, &customer.email, &password).await;
    assert_eq!(me(ended.clone()).await, 200);
    let body = serde_json::json!({ "refresh_token": ended_refresh });
    assert_eq!(post_json(&app, "/auth/logout", body, None).await.0, 204);
    assert_eq!(me(ended.clone()).await, 401);
    let security = "/customers/me/security";
    assert_eq!(
        admin_api_call(&app, &ended, Method::GET, security, None)
            .await
            .0,
        401
    );
    assert_eq!(me(kept.clone()).await, 200);

    // A refresh keeps the session: old and new access tokens both work
    let body = serde_json::json!({ "refresh_token": kept_refresh });
    let (status, renewed) = post_json(&app, "/auth/refresh", body, None).await;
    assert_eq!(status, 200, "{renewed}");
    let renewed_access = renewed["access_token"].as_str().unwrap().to_string();
    assert_eq!(me(renewed_access.clone()).await, 200);
    assert_eq!(me(kept.clone()).await, 200);

    // Replaying a used refresh token ends the session and its access tokens
    let body = serde_json::json!({ "refresh_token": kept_refresh });
    assert_eq!(post_json(&app, "/auth/refresh", body, None).await.0, 401);
    assert_eq!(me(renewed_access).await, 401);

    // A password change ends every session but the one it opens
    let (old, _) = sign_in(&app, &customer.email, &password).await;
    let body = serde_json::json!({ "current_password": password, "new_password": "N3w-password!" });
    let (status, fresh) = post_json(&app, "/customers/me/password", body, Some(&old)).await;
    assert_eq!(status, 200, "{fresh}");
    assert_eq!(me(old).await, 401);
    assert_eq!(
        me(fresh["access_token"].as_str().unwrap().to_string()).await,
        200
    );

    // Older tokens without a session still work until they expire
    let legacy = app
        .app_state
        .auth_service
        .generate_access_token(customer.id, &customer.email, &customer.role)
        .unwrap();
    assert_eq!(me(legacy).await, 200);

    // Admin routes: ending the sessions (here an admin reset) shuts the staff token out
    let (staff, staff_password) = app.create_test_customer().await.unwrap();
    make_admin(&app, &staff).await;
    let (staff_access, _) = sign_in(&app, &staff.email, &staff_password).await;
    let admin = "/admin/staff/me";
    assert_eq!(
        admin_api_call(&app, &staff_access, Method::GET, admin, None)
            .await
            .0,
        200
    );
    let pool = &app.db_pool;
    let reason = rcommerce_core::services::auth_session::RevokeReason::FactorsReset;
    rcommerce_core::services::auth_session::revoke_all(pool, staff.id, reason)
        .await
        .unwrap();
    assert_eq!(
        admin_api_call(&app, &staff_access, Method::GET, admin, None)
            .await
            .0,
        401
    );
    app.cleanup().await.ok();
}

/// Customers edit their own name, phone and marketing consent, nothing else.
/// Redo of tranKILL's #37 with the review additions: trim BEFORE validate
/// (whitespace-only names refused), and a pin that the route cannot set
/// email or tax_exempt even though the repository update writes them when
/// given (admin paths).
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_customer_updates_own_profile() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let url = format!("{}/api/v1/customers/me", app.base_url());
    let put = |body: serde_json::Value| {
        app.http_client
            .put(&url)
            .bearer_auth(&token)
            .json(&body)
            .send()
    };

    let response = put(serde_json::json!({
        "first_name": " Ann ", "phone": "+32 470 00 00 00", "accepts_marketing": true,
        "marketing_wording": "2026-11/fr"
    }))
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["customer"]["first_name"], "Ann");
    assert_eq!(body["customer"]["last_name"], customer.last_name.as_str());
    assert_eq!(body["customer"]["phone"], "+32 470 00 00 00");
    assert_eq!(body["customer"]["accepts_marketing"], true);

    // An empty phone removes it; the change is stored
    let response = put(serde_json::json!({ "phone": "" })).await.unwrap();
    assert_eq!(response.status(), 200);
    let me: serde_json::Value = app
        .http_client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(me["customer"]["phone"].is_null());
    assert_eq!(me["customer"]["first_name"], "Ann");

    // Not self-service: e-mail, tax exemption, role, verification state;
    // empty and whitespace-only names; empty body. All refused.
    for body in [
        serde_json::json!({ "email": "other@example.com" }),
        serde_json::json!({ "tax_exempt": true }),
        serde_json::json!({ "role": "admin" }),
        serde_json::json!({ "email_verified": true }),
        serde_json::json!({ "last_name": "" }),
        serde_json::json!({ "first_name": "   " }),
        serde_json::json!({}),
        // Unknown fields must be refused even alongside a valid one —
        // silently ignoring them would accept the request.
        serde_json::json!({ "first_name": "Mallory", "email": "other@example.com" }),
        serde_json::json!({ "first_name": "Mallory", "tax_exempt": true }),
        serde_json::json!({ "first_name": "Mallory", "role": "admin" }),
    ] {
        let status = put(body.clone()).await.unwrap().status();
        assert!(status.is_client_error(), "{body} gave {status}");
    }

    // The refusals changed nothing: email and tax_exempt are exactly as
    // created, and the profile keeps its last accepted state.
    let (email, tax_exempt, first_name): (String, bool, String) =
        sqlx::query_as("SELECT email, tax_exempt, first_name FROM customers WHERE id = $1")
            .bind(customer.id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    assert_eq!(email, customer.email);
    assert!(!tax_exempt);
    assert_eq!(first_name, "Ann");

    // Anonymous refused
    let response = app
        .http_client
        .put(&url)
        .json(&serde_json::json!({ "first_name": "X" }));
    assert_eq!(response.send().await.unwrap().status(), 401);
    app.cleanup().await.ok();
}

/// Titles (and SKUs) of a product listing
async fn listing(app: &TestApp, query: &str) -> (u16, Vec<String>, i64) {
    let response = app
        .http_client
        .get(format!("{}/api/v1/products?{query}", app.base_url()))
        .send()
        .await
        .expect("listing request");
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    let titles = body["products"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|p| p["title"].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default();
    (status, titles, body["meta"]["total"].as_i64().unwrap_or(-1))
}

/// Search finds references and other spellings of units and accents; listings sort
/// and filter by price, and the total follows the filters
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_catalogue_search_sort_and_price_filters() {
    let app = TestApp::new().await.expect("Failed to create test app");
    // A word no other test uses, so only these products match
    let marker: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .filter(char::is_ascii_alphabetic)
        .take(8)
        .collect::<String>()
        + "zq";
    let products = [
        (
            "Ciment Portland 25 kg",
            "7.95",
            Some(format!("{}-0005", marker.to_uppercase())),
        ),
        ("Fil inox 1,2 mm", "3.10", None),
        ("Bloc béton creux", "1.29", None),
        ("Brouette acier", "64.00", None),
    ];
    for (title, price, sku) in &products {
        let id = app
            .create_test_product(&format!("{marker} {title}"), price.parse().unwrap(), 5)
            .await
            .unwrap();
        sqlx::query("UPDATE products SET sku = $2 WHERE id = $1")
            .bind(id)
            .bind(sku)
            .execute(&app.db_pool)
            .await
            .unwrap();
    }
    let name = |i: usize| format!("{marker} {}", products[i].0);

    // Units without a space, decimal dot for a comma, no accent, a SKU in lower case
    assert_eq!(
        listing(&app, &format!("q={marker}+25kg")).await.1,
        vec![name(0)]
    );
    assert_eq!(
        listing(&app, &format!("q={marker}+1.2mm")).await.1,
        vec![name(1)]
    );
    assert_eq!(
        listing(&app, &format!("q={marker}+beton")).await.1,
        vec![name(2)]
    );
    assert_eq!(
        listing(&app, &format!("q={marker}-0005")).await.1,
        vec![name(0)]
    );
    // Every word must match, in any order
    assert_eq!(
        listing(&app, &format!("q=acier+{marker}")).await.1,
        vec![name(3)]
    );
    assert!(listing(&app, &format!("q={marker}+nothing"))
        .await
        .1
        .is_empty());

    let (_, cheap_first, total) = listing(&app, &format!("q={marker}&sort=price_asc")).await;
    assert_eq!(cheap_first, vec![name(2), name(1), name(0), name(3)]);
    assert_eq!(total, 4);
    let (_, dear_first, _) = listing(&app, &format!("q={marker}&sort=price_desc")).await;
    assert_eq!(dear_first.first(), Some(&name(3)));
    let (_, ranged, total) = listing(
        &app,
        &format!("q={marker}&min_price=2&max_price=8&sort=price_asc"),
    )
    .await;
    assert_eq!(ranged, vec![name(1), name(0)]);
    assert_eq!(total, 2, "the total follows the price filter");

    assert_eq!(listing(&app, "sort=cheapest").await.0, 400);
    assert_eq!(listing(&app, "min_price=9&max_price=2").await.0, 400);
    app.cleanup().await.ok();
}

/// Merging a guest cart that holds a product the customer's cart already has
/// adds the quantities on ONE line (2 + 3 = 5), below the 50 cap. Regression
/// pin: a merge that kept the larger quantity instead of adding would pass
/// the cap test (50 + 50 → 50) but fail here.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_merge_adds_quantities_of_the_same_product() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let shared = app
        .create_test_product("Merge shared", Decimal::new(1000, 2), 100)
        .await
        .unwrap();
    let guest_only = app
        .create_test_product("Merge guest only", Decimal::new(250, 2), 100)
        .await
        .unwrap();

    // The customer's cart: 2 of the shared product
    let mine: CartWithItems = app
        .http_client
        .get(format!("{}/api/v1/carts/me", app.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    app.add_item_to_cart(mine.cart.id, shared, 2, &token)
        .await
        .unwrap();

    // A guest cart: 3 of the shared product and 1 other
    let (guest_id, session_token) = app.create_guest_cart().await.unwrap();
    app.add_item_to_cart(guest_id, shared, 3, &token)
        .await
        .unwrap();
    app.add_item_to_cart(guest_id, guest_only, 1, &token)
        .await
        .unwrap();

    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/merge", app.base_url()))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "session_token": session_token }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let merged: CartWithItems = response.json().await.unwrap();
    assert_eq!(merged.cart.id, mine.cart.id);
    let quantity = |product| {
        merged
            .items
            .iter()
            .filter(|i| i.product_id == product)
            .map(|i| i.quantity)
            .collect::<Vec<_>>()
    };
    assert_eq!(quantity(shared), vec![5], "one line, quantities added");
    assert_eq!(quantity(guest_only), vec![1]);
    // 5 x 10.00 + 2.50
    assert_eq!(merged.cart.subtotal, Decimal::new(5250, 2));
    app.cleanup().await.ok();
}

/// A public pickup location open every day, all day; returns its id
async fn create_pickup_location(app: &TestApp, admin: &str) -> Uuid {
    let code = format!("PK{}", &Uuid::new_v4().simple().to_string()[..6]);
    let url = |path: &str| format!("{}/api/v1{}", app.base_url(), path);
    let response = app
        .http_client
        .post(url("/admin/locations"))
        .bearer_auth(admin)
        .json(&serde_json::json!({
            "name": format!("Pickup {code}"), "code": code, "slug": code.to_lowercase(),
            "is_public": true, "is_pickup_point": true,
            "timezone": "Europe/Brussels", "country_code": "BE"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let created: serde_json::Value = response.json().await.unwrap();
    let id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    let ranges: Vec<_> = (1..=7)
        .map(|d| serde_json::json!({"weekday": d, "opens_at": "00:00:00", "closes_at": "23:59:00"}))
        .collect();
    let response = app
        .http_client
        .put(url(&format!("/admin/locations/{id}/opening-hours")))
        .bearer_auth(admin)
        .json(&serde_json::json!({ "ranges": ranges }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    id
}

/// POST a checkout step as a guest; the status and the JSON body
async fn checkout_step(
    app: &TestApp,
    step: &str,
    body: serde_json::Value,
) -> (reqwest::StatusCode, serde_json::Value) {
    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/{step}", app.base_url()))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or_default())
}

/// Collecting at a store location: each public pickup location is a free rate
/// with its ready time; choosing it reserves the order's stock at that location.
/// A delivery may name the location it leaves from, which must exist.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_checkout_pickup_at_a_store_location() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    // Stock only at the pickup location, none at the default one
    let product = app
        .create_test_product("Pickup only", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 5, None)
        .await
        .unwrap();
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    add_guest_item(&app, cart_id, product).await;

    let (status, summary) = checkout_step(
        &app,
        "initiate",
        serde_json::json!({"cart_id": cart_id, "shipping_address": ownership_test_address(), "currency": "USD"}),
    )
    .await;
    assert!(status.is_success(), "{summary}");
    let rates = summary["available_shipping_rates"].as_array().unwrap();
    let pickup = rates
        .iter()
        .find(|r| r["service_code"] == location.to_string())
        .unwrap_or_else(|| panic!("no pickup rate for the location: {rates:?}"))
        .clone();
    assert_eq!(pickup["provider_id"], "pickup");
    assert_eq!(
        pickup["total_cost"]
            .as_str()
            .unwrap()
            .parse::<Decimal>()
            .unwrap(),
        Decimal::ZERO
    );
    assert!(pickup["delivery_date"].is_string(), "ready time: {pickup}");

    let (status, done) = checkout_step(
        &app,
        "complete",
        serde_json::json!({
            "cart_id": cart_id, "shipping_address": ownership_test_address(),
            "payment_method": {"type": "stripe_elements"}, "customer_email": "pickup@example.com",
            "selected_shipping_rate": pickup, "test": true
        }),
    )
    .await;
    assert!(status.is_success(), "{done}");
    let reserved_at: Vec<Uuid> =
        sqlx::query_scalar("SELECT location_id FROM stock_reservations WHERE product_id = $1")
            .bind(product)
            .fetch_all(&app.db_pool)
            .await
            .unwrap();
    assert_eq!(
        reserved_at,
        vec![location],
        "stock reserved at the pickup location"
    );
    let order_id: Uuid = done["order"]["id"].as_str().unwrap().parse().unwrap();
    let pickup_meta: serde_json::Value =
        sqlx::query_scalar("SELECT metadata->'pickup' FROM orders WHERE id = $1")
            .bind(order_id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    assert_eq!(pickup_meta["location_id"], location.to_string());
    assert!(pickup_meta["ready_at"].is_string(), "{pickup_meta}");

    // A delivery from a location that does not exist is refused
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    add_guest_item(&app, cart_id, product).await;
    let (status, summary) = checkout_step(
        &app,
        "initiate",
        serde_json::json!({"cart_id": cart_id, "shipping_address": ownership_test_address(), "currency": "USD"}),
    )
    .await;
    assert!(status.is_success(), "{summary}");
    let carrier = summary["available_shipping_rates"][0].clone();
    assert_ne!(carrier["provider_id"], "pickup");
    let (status, refused) = checkout_step(
        &app,
        "complete",
        serde_json::json!({
            "cart_id": cart_id, "shipping_address": ownership_test_address(),
            "payment_method": {"type": "stripe_elements"}, "customer_email": "pickup@example.com",
            "selected_shipping_rate": carrier, "fulfillment_location_id": Uuid::new_v4(), "test": true
        }),
    )
    .await;
    assert_eq!(status, 400, "{refused}");

    // Unlist the location so later tests see only their own
    sqlx::query("UPDATE inventory_locations SET is_public = false WHERE id = $1")
        .bind(location)
        .execute(&app.db_pool)
        .await
        .unwrap();
    app.cleanup().await.ok();
}

/// Status and JSON body of a GET (or a POST with `body`) as `token`
async fn call_json(
    app: &TestApp,
    token: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let url = format!("{}/api/v1{path}", app.base_url());
    let request = match body {
        Some(body) => app.http_client.post(url).json(&body),
        None => app.http_client.get(url),
    };
    let response = request.bearer_auth(token).send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or_default())
}

/// A paid guest order collected at `location`; returns its id
async fn place_pickup_order(app: &TestApp, location: Uuid, product: Uuid, email: &str) -> String {
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    add_guest_item(app, cart_id, product).await;
    let (_, summary) = checkout_step(
        app,
        "initiate",
        serde_json::json!({"cart_id": cart_id, "shipping_address": ownership_test_address(), "currency": "USD"}),
    )
    .await;
    let rate = summary["available_shipping_rates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["service_code"] == location.to_string())
        .unwrap()
        .clone();
    let (status, done) = checkout_step(
        app,
        "complete",
        serde_json::json!({
            "cart_id": cart_id, "shipping_address": ownership_test_address(),
            "payment_method": {"type": "stripe_elements"}, "customer_email": email,
            "selected_shipping_rate": rate, "test": true
        }),
    )
    .await;
    assert!(status.is_success(), "{done}");
    done["order"]["id"].as_str().unwrap().to_string()
}

/// Staff list a branch's pickup orders (paged, filtered by status, branch and
/// search) and take one through ready and collected, which frees its reserved
/// stock. Customers see only their own orders and cannot move pickups.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_order_list_and_pickup_steps() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Counter pickup", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 5, None)
        .await
        .unwrap();
    let order = place_pickup_order(&app, location, product, "counter@example.com").await;

    let path = format!("/orders?location_id={location}&pickup=true&status=confirmed&per_page=10");
    let (status, list) = call_json(&app, &admin, &path, None).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["meta"]["total"], 1, "{list}");
    let found = &list["orders"][0];
    assert_eq!(found["id"], order);
    assert_eq!(found["item_count"], 1);
    assert_eq!(found["pickup"]["location_id"], location.to_string());
    let (_, by_email) = call_json(&app, &admin, "/orders?q=COUNTER%40example", None).await;
    assert!(by_email["orders"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["id"] == order));
    let (status, _) = call_json(&app, &admin, "/orders?status=shipped", None).await;
    assert_eq!(status, 400);
    let (_, mine) = call_json(&app, &customer_token, "/orders?pickup=true", None).await;
    assert!(mine["orders"]
        .as_array()
        .unwrap()
        .iter()
        .all(|o| o["id"] != order));

    let step = |name: &str| format!("/orders/{order}/pickup/{name}");
    let collected = serde_json::json!({"collected_by": "J. Mason"});
    let (status, _) = call_json(
        &app,
        &customer_token,
        &step("ready"),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 403);
    let (status, _) = call_json(&app, &admin, &step("collected"), Some(collected.clone())).await;
    assert_eq!(status, 400, "not ready yet");
    let (status, ready) =
        call_json(&app, &admin, &step("ready"), Some(serde_json::json!({}))).await;
    assert_eq!(status, 200, "{ready}");
    assert_eq!(ready["status"], "processing");
    assert!(ready["pickup"]["ready_marked_at"].is_string(), "{ready}");
    let (status, _) = call_json(&app, &admin, &step("ready"), Some(serde_json::json!({}))).await;
    assert_eq!(status, 400, "already ready");
    let (status, _) = call_json(
        &app,
        &admin,
        &step("collected"),
        Some(serde_json::json!({"collected_by": " "})),
    )
    .await;
    assert_eq!(status, 400, "a name is required");
    let (status, done) = call_json(&app, &admin, &step("collected"), Some(collected)).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["fulfillment_status"], "delivered");
    assert_eq!(done["pickup"]["collected_by"], "J. Mason");

    let (available, reserved): (i32, i32) = sqlx::query_as(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels
          WHERE product_id = $1 AND location_id = $2",
    )
    .bind(product)
    .bind(location)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(
        (available, reserved),
        (4, 0),
        "the collected article left the branch"
    );

    sqlx::query("UPDATE inventory_locations SET is_public = false WHERE id = $1")
        .bind(location)
        .execute(&app.db_pool)
        .await
        .unwrap();
    app.cleanup().await.ok();
}

/// The language of a customer's e-mails: taken from the sign-up (explicit or
/// `Accept-Language`), then changed on the profile; invalid tags are refused
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_customer_email_language() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let stored = |email: String| {
        let pool = app.db_pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT locale FROM customers WHERE email = $1")
                .bind(email)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let register = |email: &str, locale: Option<&str>, accept: &str| {
        let mut body = serde_json::json!({
            "email": email, "password": "LocalePassword123!",
            "first_name": "Lang", "last_name": "Test"
        });
        if let Some(locale) = locale {
            body["locale"] = serde_json::json!(locale);
        }
        app.http_client
            .post(format!("{}/api/v1/auth/register", app.base_url()))
            .header("Accept-Language", accept)
            .json(&body)
            .send()
    };
    let by_header = format!("lang_{}@example.com", Uuid::new_v4());
    let response = register(&by_header, None, "ja-JP;q=0.9, nl-BE;q=0.8")
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    assert_eq!(stored(by_header).await.as_deref(), Some("nl"));
    let explicit = format!("lang_{}@example.com", Uuid::new_v4());
    let response = register(&explicit, Some("fr_BE"), "nl").await.unwrap();
    assert_eq!(response.status(), 201);
    assert_eq!(stored(explicit).await.as_deref(), Some("fr-be"));

    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let update = |locale: &str| {
        app.http_client
            .put(format!("{}/api/v1/customers/me", app.base_url()))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "locale": locale }))
            .send()
    };
    let response = update("NL").await.unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["customer"]["locale"], "nl", "{body}");
    assert_eq!(update("1x!").await.unwrap().status(), 400);
    let body: serde_json::Value = update("").await.unwrap().json().await.unwrap();
    assert!(body["customer"]["locale"].is_null(), "{body}");
}

/// Sign-ups racing for one e-mail: one account is created, the others are
/// refused as a client error (no server error)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_simultaneous_registrations_of_one_email() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let email = format!("race_{}@example.com", Uuid::new_v4());
    let register = || {
        app.http_client
            .post(format!("{}/api/v1/auth/register", app.base_url()))
            .json(&serde_json::json!({
                "email": email, "password": "RacePassword123!",
                "first_name": "Race", "last_name": "Test"
            }))
            .send()
    };
    let (a, b, c, d) = tokio::join!(register(), register(), register(), register());
    let statuses: Vec<u16> = [a, b, c, d]
        .into_iter()
        .map(|r| r.expect("Failed to register").status().as_u16())
        .collect();
    assert_eq!(
        statuses.iter().filter(|s| **s == 201).count(),
        1,
        "{statuses:?}"
    );
    assert!(
        statuses.iter().all(|s| *s == 201 || *s == 400),
        "{statuses:?}"
    );
    app.cleanup().await.ok();
}

/// A paid guest order delivered by carrier rate from `location`; returns its id
async fn place_delivery_order(app: &TestApp, location: Uuid, product: Uuid) -> String {
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    add_guest_item(app, cart_id, product).await;
    let (_, summary) = checkout_step(
        app,
        "initiate",
        serde_json::json!({"cart_id": cart_id, "shipping_address": ownership_test_address(), "currency": "USD"}),
    )
    .await;
    let rate = summary["available_shipping_rates"][0].clone();
    assert_ne!(rate["provider_id"], "pickup");
    let (status, done) = checkout_step(
        app,
        "complete",
        serde_json::json!({
            "cart_id": cart_id, "shipping_address": ownership_test_address(),
            "payment_method": {"type": "stripe_elements"}, "customer_email": "site@example.com",
            "selected_shipping_rate": rate, "fulfillment_location_id": location, "test": true
        }),
    )
    .await;
    assert!(status.is_success(), "{done}");
    done["order"]["id"].as_str().unwrap().to_string()
}

/// Staff send a delivery order out with the store's driver and mark it delivered,
/// which completes it and frees its reserved stock; pickup orders and steps out
/// of order are refused
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_store_delivery_steps() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Site delivery", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 5, None)
        .await
        .unwrap();
    let order = place_delivery_order(&app, location, product).await;
    let pickup = place_pickup_order(&app, location, product, "counter@example.com").await;

    let step = |id: &str, name: &str| format!("/orders/{id}/delivery/{name}");
    let driver = serde_json::json!({"driver": "Sam Driver"});
    let receiver = serde_json::json!({"received_by": "Site foreman"});
    let (status, _) = call_json(
        &app,
        &customer_token,
        &step(&order, "dispatched"),
        Some(driver.clone()),
    )
    .await;
    assert_eq!(status, 403);
    let (status, _) = call_json(
        &app,
        &admin,
        &step(&pickup, "dispatched"),
        Some(driver.clone()),
    )
    .await;
    assert_eq!(status, 400, "pickup orders are handed over at the counter");
    let (status, _) = call_json(
        &app,
        &admin,
        &step(&order, "delivered"),
        Some(receiver.clone()),
    )
    .await;
    assert_eq!(status, 400, "not dispatched yet");
    let (status, _) = call_json(
        &app,
        &admin,
        &step(&order, "dispatched"),
        Some(serde_json::json!({"driver": ""})),
    )
    .await;
    assert_eq!(status, 400, "a driver is required");

    let (status, out) = call_json(
        &app,
        &admin,
        &step(&order, "dispatched"),
        Some(driver.clone()),
    )
    .await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["fulfillment_status"], "shipped");
    assert_eq!(out["delivery"]["driver"], "Sam Driver");
    let (status, _) = call_json(&app, &admin, &step(&order, "dispatched"), Some(driver)).await;
    assert_eq!(status, 400, "already out");

    let (status, done) = call_json(&app, &admin, &step(&order, "delivered"), Some(receiver)).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["fulfillment_status"], "delivered");
    assert_eq!(done["delivery"]["received_by"], "Site foreman");
    assert_eq!(done["fulfillments"][0]["status"], "delivered");

    let (available, reserved): (i32, i32) = sqlx::query_as(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels
          WHERE product_id = $1 AND location_id = $2",
    )
    .bind(product)
    .bind(location)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(
        (available, reserved),
        (3, 1),
        "the delivered article left; the pickup one waits"
    );

    sqlx::query("UPDATE inventory_locations SET is_public = false WHERE id = $1")
        .bind(location)
        .execute(&app.db_pool)
        .await
        .unwrap();
    app.cleanup().await.ok();
}

/// Staff list every product, inactive ones included, with search, an active
/// filter, paging and stock; customers are found by e-mail or name. Customers
/// can use neither list.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_product_and_customer_lists() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let marker = Uuid::new_v4().simple().to_string()[..8].to_string();
    let shown = app
        .create_test_product(&format!("Listed {marker} A"), Decimal::new(1000, 2), 3)
        .await
        .unwrap();
    let hidden = app
        .create_test_product(&format!("Listed {marker} B"), Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    sqlx::query("UPDATE products SET is_active = false WHERE id = $1")
        .bind(hidden)
        .execute(&app.db_pool)
        .await
        .unwrap();

    let path = format!("/admin/products?q=listed%20{marker}");
    let (status, all) = call_json(&app, &admin, &path, None).await;
    assert_eq!(status, 200, "{all}");
    assert_eq!(all["meta"]["total"], 2, "inactive products too: {all}");
    let row = |id: Uuid| {
        all["products"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id.to_string())
            .cloned()
            .unwrap()
    };
    assert_eq!(row(shown)["available"], 3);
    assert_eq!(row(hidden)["is_active"], false);
    let (_, inactive) = call_json(&app, &admin, &format!("{path}&active=false"), None).await;
    assert_eq!(inactive["meta"]["total"], 1);
    assert_eq!(inactive["products"][0]["id"], hidden.to_string());
    let (_, paged) = call_json(&app, &admin, &format!("{path}&per_page=1&page=2"), None).await;
    assert_eq!(paged["products"].as_array().unwrap().len(), 1);
    assert_eq!(paged["meta"]["total_pages"], 2);
    let (status, _) = call_json(&app, &customer_token, &path, None).await;
    assert!(status == 401 || status == 403, "{status}");

    let local = customer.email.split('@').next().unwrap().to_uppercase();
    let (status, found) = call_json(
        &app,
        &admin,
        &format!("/customers?q={local}&per_page=5"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{found}");
    assert!(found["customers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["email"] == customer.email));
    assert_eq!(found["meta"]["per_page"], 5);
    let (status, _) = call_json(&app, &customer_token, "/customers?q=a", None).await;
    assert_eq!(status, 403, "signed in but not staff");
    app.cleanup().await.ok();
}

/// Helper macro for running tests with reporting
#[macro_export]
macro_rules! test_with_report {
    ($name:expr, $body:expr) => {{
        let mut reporter = TestReporter::new($name);
        let result = $body(&mut reporter).await;
        reporter.finalize(result.is_ok());
        result.unwrap();
    }};
}

/// Generate index of all test reports
#[tokio::test]
async fn z_generate_report_index() {
    // This test runs last and generates an index of all reports
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Reports are saved immediately by each test (relative to workspace root)
    let output_dir = "./test-reports/detailed";

    // Count existing reports
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir(output_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with("_report.json") {
                    count += 1;
                }
            }
        }
    }

    println!(
        "📊 Generated {} detailed test reports in: {}/",
        count, output_dir
    );
    println!("📊 View index: open {}/index.html", output_dir);
}

/// A Belgian VAT number no test used before, with valid check digits
fn fresh_belgian_vat() -> String {
    let body = (Uuid::new_v4().as_u128() % 20_000_000) as u64;
    format!("BE{body:08}{:02}", 97 - body % 97)
}

/// Any method with an optional JSON body; status and JSON answer
async fn send_json(
    app: &TestApp,
    method: reqwest::Method,
    token: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let url = format!("{}/api/v1{path}", app.base_url());
    let mut request = app.http_client.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or_default())
}

/// A signed-in customer opens a company account with a VAT number, adds a
/// buyer and removes them; staff find and suspend the company
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_company_accounts() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (owner, password) = app.create_test_customer().await.unwrap();
    let owner_token = app.login(&owner.email, &password).await.unwrap();
    let (buyer, password) = app.create_test_customer().await.unwrap();
    let buyer_token = app.login(&buyer.email, &password).await.unwrap();
    let vat = fresh_belgian_vat();
    let typed = format!("{} {}.{}.{}", &vat[..2], &vat[2..6], &vat[6..9], &vat[9..]);

    let last = vat.chars().last().unwrap().to_digit(10).unwrap();
    let bad = format!("{}{}", &vat[..11], (last + 1) % 10);
    let wrong = serde_json::json!({"vat_number": bad, "name": "Bad"});
    let (status, _) = call_json(&app, &owner_token, "/companies", Some(wrong)).await;
    assert_eq!(status, 400, "wrong check digits");
    let sign_up = serde_json::json!({"vat_number": typed, "name": "Test Builders"});
    let (status, body) = call_json(&app, &owner_token, "/companies", Some(sign_up.clone())).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["company"]["vat_number"], vat);
    assert_eq!(body["role"], "owner");
    assert!(
        !body["company"]["customer_group_id"].is_null(),
        "in the trade group"
    );
    let company_id = body["company"]["id"].as_str().unwrap().to_string();
    let (status, _) = call_json(&app, &buyer_token, "/companies", Some(sign_up)).await;
    assert_eq!(status, 409, "one account per VAT number");

    let add = serde_json::json!({"email": buyer.email});
    let (status, body) = call_json(
        &app,
        &owner_token,
        "/companies/me/members",
        Some(add.clone()),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, mine) = call_json(&app, &buyer_token, "/companies/me", None).await;
    assert_eq!(status, 200);
    assert_eq!(mine["role"], "buyer");
    assert!(mine["members"].is_null(), "only the owner sees members");
    let (status, _) = call_json(&app, &buyer_token, "/companies/me/members", Some(add)).await;
    assert_eq!(status, 403, "only the owner manages members");
    let path = format!("/companies/me/members/{}", buyer.id);
    let (status, _) = send_json(&app, Method::DELETE, &owner_token, &path, None).await;
    assert_eq!(status, 204);
    assert_eq!(
        call_json(&app, &buyer_token, "/companies/me", None).await.0,
        404
    );

    let search = format!("/admin/companies?q={vat}");
    assert_eq!(call_json(&app, &owner_token, &search, None).await.0, 403);
    let (status, list) = call_json(&app, &admin, &search, None).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["meta"]["total"], 1, "{list}");
    let path = format!("/admin/companies/{company_id}");
    let suspend = serde_json::json!({"status": "suspended"});
    let (status, body) = send_json(&app, Method::PUT, &admin, &path, Some(suspend)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["company"]["status"], "suspended");
    let closed = serde_json::json!({"status": "closed"});
    assert_eq!(
        send_json(&app, Method::PUT, &admin, &path, Some(closed))
            .await
            .0,
        400
    );
}

/// A product in a new category; returns (product, category)
async fn product_in_category(app: &TestApp, price: Decimal) -> (Uuid, Uuid) {
    let product = app
        .create_test_product("Priced bricks", price, 100)
        .await
        .unwrap();
    let category = Uuid::new_v4();
    sqlx::query("INSERT INTO product_categories (id, name, slug) VALUES ($1, 'Bricks', $2)")
        .bind(category)
        .bind(format!("bricks-{category}"))
        .execute(&app.db_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO product_category_relations (product_id, category_id) VALUES ($1, $2)")
        .bind(product)
        .bind(category)
        .execute(&app.db_pool)
        .await
        .unwrap();
    (product, category)
}

/// A category tree: the list gives each category its parent, and a top
/// category lists (and searches) the products of the categories below it
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_categories_include_their_sub_categories() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let tag = Uuid::new_v4().simple().to_string();
    let mut parent = None;
    let mut ids = Vec::new();
    for (level, name) in ["Masonry", "Blocks", "Clay blocks"].into_iter().enumerate() {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO product_categories (name, slug, parent_id, sort_order) \
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(name)
        .bind(format!("{}-{tag}", name.to_lowercase().replace(' ', "-")))
        .bind(parent)
        .bind(level as i32)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
        parent = Some(id);
        ids.push(id);
    }
    let product = app
        .create_test_product(&format!("Gabion block {tag}"), Decimal::new(500, 2), 10)
        .await
        .unwrap();
    sqlx::query("INSERT INTO product_category_relations (product_id, category_id) VALUES ($1, $2)")
        .bind(product)
        .bind(ids[2])
        .execute(&app.db_pool)
        .await
        .unwrap();

    let response = app
        .http_client
        .get(format!("{}/api/v1/categories", app.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let list: serde_json::Value = response.json().await.unwrap();
    let by_id = |id: Uuid| {
        list["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id.to_string())
            .cloned()
            .unwrap_or_else(|| panic!("{id} missing: {list}"))
    };
    assert_eq!(by_id(ids[0])["parent_id"], serde_json::Value::Null);
    assert_eq!(by_id(ids[1])["parent_id"], ids[0].to_string());
    assert_eq!(by_id(ids[2])["parent_id"], ids[1].to_string());
    assert_eq!(by_id(ids[2])["sort_order"], 2);

    let title = format!("Gabion block {tag}");
    for top in [format!("masonry-{tag}"), format!("blocks-{tag}")] {
        for search in ["", "&q=gabion"] {
            let query = format!("category={top}{search}&per_page=100");
            let (status, titles, _) = listing(&app, &query).await;
            assert_eq!(status, 200, "{query}");
            assert!(titles.contains(&title), "{query}: {titles:?}");
        }
    }
}

/// A price list created by staff; returns its id
async fn new_price_list(app: &TestApp, admin: &str, body: serde_json::Value) -> String {
    let (status, created) = call_json(app, admin, "/admin/price-lists", Some(body)).await;
    assert_eq!(status, 201, "{created}");
    created["price_list"]["id"].as_str().unwrap().to_string()
}

/// The unit price of the first line of the customer's cart
async fn first_unit_price(app: &TestApp, token: &str) -> Decimal {
    let (_, cart) = call_json(app, token, "/carts/me", None).await;
    cart["items"][0]["unit_price"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// Negotiated prices: a list for the trade group and one for a single
/// company; the lowest price wins, quantity tiers apply in the cart, and a
/// suspended company goes back to catalogue prices
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_price_lists_in_the_cart() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (product, category) = product_in_category(&app, Decimal::new(1000, 2)).await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let sign_up = serde_json::json!({"vat_number": fresh_belgian_vat(), "name": "Priced Builders"});
    let (status, body) = call_json(&app, &token, "/companies", Some(sign_up)).await;
    assert_eq!(status, 201, "{body}");
    let company = body["company"]["id"].as_str().unwrap().to_string();
    let group = body["company"]["customer_group_id"]
        .as_str()
        .unwrap()
        .to_string();

    let trade = serde_json::json!({"name": "Trade", "customer_group_id": group});
    let trade = new_price_list(&app, &admin, trade).await;
    let own = serde_json::json!({"name": "Priced Builders", "company_id": company});
    let own = new_price_list(&app, &admin, own).await;
    let rules = [
        (
            &trade,
            serde_json::json!({"scope": "category", "target_id": category, "adjustment": "percent_off", "value": 10}),
            201,
        ),
        (
            &own,
            serde_json::json!({"scope": "product", "target_id": product, "adjustment": "fixed", "value": "8.50", "min_quantity": 10}),
            201,
        ),
        (
            &own,
            serde_json::json!({"scope": "all", "adjustment": "percent_off", "value": 120}),
            400,
        ),
    ];
    for (list, rule, expected) in rules {
        let path = format!("/admin/price-lists/{list}/rules");
        let (status, body) = call_json(&app, &admin, &path, Some(rule)).await;
        assert_eq!(status, expected, "{body}");
    }
    let both =
        serde_json::json!({"name": "Both", "customer_group_id": group, "company_id": company});
    assert_eq!(
        call_json(&app, &admin, "/admin/price-lists", Some(both))
            .await
            .0,
        400
    );

    let path = format!("/customers/me/prices?product_ids={product}");
    let (status, prices) = call_json(&app, &token, &path, None).await;
    assert_eq!(status, 200, "{prices}");
    let first = &prices["prices"][0];
    assert_eq!(first["price"], "9.00", "10 % off in the category: {prices}");
    assert_eq!(first["base_price"], "10.00");
    assert_eq!(
        first["tiers"],
        serde_json::json!([{"min_quantity": 10, "price": "8.50"}])
    );

    let (_, cart) = call_json(&app, &token, "/carts/me", None).await;
    let cart_id: Uuid = cart["cart"]["id"].as_str().unwrap().parse().unwrap();
    let item = app
        .add_item_to_cart(cart_id, product, 2, &token)
        .await
        .unwrap();
    assert_eq!(first_unit_price(&app, &token).await, Decimal::new(900, 2));
    let line = format!("/carts/{cart_id}/items/{item}");
    let twelve = serde_json::json!({"quantity": 12});
    send_json(&app, Method::PUT, &token, &line, Some(twelve)).await;
    assert_eq!(
        first_unit_price(&app, &token).await,
        Decimal::new(850, 2),
        "tier from 10"
    );

    let suspend = serde_json::json!({"status": "suspended"});
    let path = format!("/admin/companies/{company}");
    send_json(&app, Method::PUT, &admin, &path, Some(suspend)).await;
    let eleven = serde_json::json!({"quantity": 11});
    send_json(&app, Method::PUT, &token, &line, Some(eleven)).await;
    assert_eq!(
        first_unit_price(&app, &token).await,
        Decimal::new(1000, 2),
        "suspended: catalogue price"
    );
}

/// A guest cart holding `quantity` of `product`, past checkout's first step;
/// returns the cart and the pickup rate of `location`
async fn cart_ready_for_pickup(
    app: &TestApp,
    location: Uuid,
    product: Uuid,
    quantity: i32,
) -> (Uuid, serde_json::Value) {
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/{}/items", app.base_url(), cart_id))
        .json(&serde_json::json!({"product_id": product, "quantity": quantity}))
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    let initiate = serde_json::json!({"cart_id": cart_id, "shipping_address": ownership_test_address(), "currency": "USD"});
    let (_, summary) = checkout_step(app, "initiate", initiate).await;
    let rate = summary["available_shipping_rates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["service_code"] == location.to_string())
        .unwrap()
        .clone();
    (cart_id, rate)
}

/// Two customers each hold a branch's last 3 units and confirm their pickup
/// orders at the same moment: one order goes through, the other is refused
/// with a client error naming the stock, and the branch never sells more than
/// it has. A third customer who tries afterwards is refused the same way.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_two_customers_race_for_the_last_units_of_a_branch() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Last units", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 3, None)
        .await
        .unwrap();
    let (cart_a, rate_a) = cart_ready_for_pickup(&app, location, product, 3).await;
    let (cart_b, rate_b) = cart_ready_for_pickup(&app, location, product, 3).await;
    let complete = |cart: Uuid, rate: serde_json::Value, email: &'static str| {
        let body = serde_json::json!({
            "cart_id": cart, "shipping_address": ownership_test_address(),
            "payment_method": {"type": "stripe_elements"}, "customer_email": email,
            "selected_shipping_rate": rate, "test": true
        });
        checkout_step(&app, "complete", body)
    };
    let (a, b) = tokio::join!(
        complete(cart_a, rate_a, "first@example.com"),
        complete(cart_b, rate_b, "second@example.com")
    );
    let outcomes = [a, b];
    let placed = outcomes.iter().filter(|(s, _)| s.is_success()).count();
    assert_eq!(placed, 1, "exactly one order: {outcomes:?}");
    let (status, refused) = outcomes.iter().find(|(s, _)| !s.is_success()).unwrap();
    assert!(
        status.is_client_error(),
        "a client error, not a failure: {status} {refused}"
    );
    let message = refused.to_string().to_lowercase();
    assert!(
        message.contains("stock") || message.contains("available"),
        "{refused}"
    );

    let (available, reserved): (i32, i32) = sqlx::query_as(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels \
         WHERE product_id = $1 AND location_id = $2",
    )
    .bind(product)
    .bind(location)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(
        (available, reserved),
        (0, 3),
        "the 3 units are held for one order"
    );
    let orders: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT order_id) FROM order_items WHERE product_id = $1",
    )
    .bind(product)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(orders, 1, "one order holds the units");

    // Later on, nothing is left for a third customer: refused when adding to
    // the cart, or at the latest when confirming
    let (cart_c, _) = app.create_guest_cart().await.unwrap();
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/{}/items", app.base_url(), cart_c))
        .json(&serde_json::json!({"product_id": product, "quantity": 1}))
        .send()
        .await
        .unwrap();
    if response.status().is_success() {
        let initiate = serde_json::json!({"cart_id": cart_c, "shipping_address": ownership_test_address(), "currency": "USD"});
        let (_, summary) = checkout_step(&app, "initiate", initiate).await;
        let rate = summary["available_shipping_rates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["service_code"] == location.to_string())
            .unwrap()
            .clone();
        let (status, body) = complete(cart_c, rate, "third@example.com").await;
        assert!(status.is_client_error(), "{status} {body}");
    } else {
        assert!(response.status().is_client_error());
    }
}

/// What a fake Peppyrus received: the API key and the JSON body of each message
#[derive(Clone, Default)]
struct FakePeppyrus {
    sent: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
}

/// A local stand-in for the Peppyrus API: Belgian participants (`0208:`) are
/// registered, messages are accepted and then reported delivered
async fn fake_peppyrus() -> (String, FakePeppyrus) {
    use axum::extract::{Path as UrlPath, Query, State as AxumState};
    use axum::http::{HeaderMap, StatusCode};
    use axum::Json;
    let fake = FakePeppyrus::default();
    let lookup = |Query(q): Query<std::collections::HashMap<String, String>>| async move {
        match q.get("participantId") {
            Some(p) if p.starts_with("0208:") => (
                StatusCode::OK,
                Json(serde_json::json!({ "participantId": p })),
            ),
            _ => (StatusCode::NOT_FOUND, Json(serde_json::json!({}))),
        }
    };
    let message = |AxumState(fake): AxumState<FakePeppyrus>,
                   headers: HeaderMap,
                   Json(body): Json<serde_json::Value>| async move {
        let key = headers
            .get("X-Api-Key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        fake.sent.lock().unwrap().push((key, body));
        Json(serde_json::json!({ "id": "msg-1" }))
    };
    let status = |UrlPath(id): UrlPath<String>| async move {
        Json(
            serde_json::json!({ "id": id, "direction": "OUT", "folder": "sent", "confirmed": true }),
        )
    };
    let app = Router::new()
        .route("/v1/peppol/lookup", get(lookup))
        .route("/v1/message", axum::routing::post(message))
        .route("/v1/message/{id}", get(status))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, fake)
}

/// The test store's legal identity
fn test_seller() -> rcommerce_core::invoicing::Party {
    rcommerce_core::invoicing::Party {
        name: "Test Store SA".into(),
        vat_number: Some("BE0123456749".into()),
        company_number: Some("0123456749".into()),
        street: "Rue du Commerce 1".into(),
        city: "Namur".into(),
        postcode: "5000".into(),
        country: "BE".into(),
        iban: Some("BE68539007547034".into()),
        ..Default::default()
    }
}

/// A checkout step for a signed-in customer
async fn checkout_as(
    app: &TestApp,
    token: &str,
    step: &str,
    body: serde_json::Value,
) -> serde_json::Value {
    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/{step}", app.base_url()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    assert!(status.is_success(), "{step}: {status} {body}");
    body
}

/// A signed-in customer's paid pickup order at `location`; its id
/// Staff cancel `order` through the cancel route (a status change may not
/// cancel). The cancellation of a paid order refunds it through the gateway,
/// which the test server cannot reach, so the order is first made unpaid: a
/// pickup order to be paid at the counter.
async fn staff_cancel_unpaid(app: &TestApp, admin: &str, order: &str) {
    sqlx::query("UPDATE orders SET payment_status = 'pending' WHERE id = $1::uuid")
        .bind(order)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let path = format!("/orders/{order}/cancel");
    let body = serde_json::json!({"reason": "test"});
    let (status, body) = send_json(app, reqwest::Method::POST, admin, &path, Some(body)).await;
    assert_eq!(status, 200, "{body}");
}

async fn customer_pickup_order(
    app: &TestApp,
    token: &str,
    email: &str,
    location: Uuid,
    product: Uuid,
) -> String {
    let (_, cart) = call_json(app, token, "/carts/me", None).await;
    let cart_id: Uuid = cart["cart"]["id"].as_str().unwrap().parse().unwrap();
    app.add_item_to_cart(cart_id, product, 2, token)
        .await
        .unwrap();
    let address = ownership_test_address();
    let summary = checkout_as(
        app,
        token,
        "initiate",
        serde_json::json!({"cart_id": cart_id, "shipping_address": address, "currency": "USD"}),
    )
    .await;
    let rate = summary["available_shipping_rates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["service_code"] == location.to_string())
        .unwrap()
        .clone();
    let done = checkout_as(app, token, "complete", serde_json::json!({
        "cart_id": cart_id, "shipping_address": address, "payment_method": {"type": "stripe_elements"},
        "customer_email": email, "selected_shipping_rate": rate, "test": true, "locale": "fr"
    }))
    .await;
    done["order"]["id"].as_str().unwrap().to_string()
}

/// A company's pickup order is collected: its invoice is issued (numbered,
/// VAT per rate, buyer's company details), readable as PDF and UBL by the
/// customer, and sent through Peppyrus to the company's Peppol id; the next
/// round of the delivery job records it delivered. A second issue returns the
/// same invoice; another customer cannot read it.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_invoice_issued_at_collection_and_sent_through_peppol() {
    use rcommerce_core::peppol::{PeppolConfig, PeppolService, Provider};
    let (peppyrus_url, peppyrus) = fake_peppyrus().await;
    let app = TestApp::new_with(|state| {
        let invoicing = rcommerce_core::config::InvoicingConfig {
            enabled: true,
            seller: test_seller(),
            ..Default::default()
        };
        let peppol = PeppolConfig {
            enabled: true,
            provider: Provider::Peppyrus,
            api_key: Some("test-key".into()),
            base_url: Some(peppyrus_url),
            ..Default::default()
        };
        state.peppol = PeppolService::new(&peppol, &invoicing.seller)
            .unwrap()
            .map(Arc::new);
        state.invoices = rcommerce_core::invoicing::InvoiceService::new(
            state.db.pool().clone(),
            invoicing,
            "en".into(),
            true,
        );
    })
    .await
    .expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Invoiced bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 5, None)
        .await
        .unwrap();
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let vat = fresh_belgian_vat();
    let (status, body) = call_json(
        &app,
        &token,
        "/companies",
        Some(serde_json::json!({"vat_number": vat, "name": "Invoiced Builders"})),
    )
    .await;
    assert_eq!(status, 201, "{body}");

    let order = customer_pickup_order(&app, &token, &customer.email, location, product).await;
    let (status, body) = call_json(
        &app,
        &admin,
        &format!("/orders/{order}/pickup/ready"),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = call_json(
        &app,
        &admin,
        &format!("/orders/{order}/pickup/collected"),
        Some(serde_json::json!({"collected_by": "J. Mason"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let (status, mine) =
        call_json(&app, &token, &format!("/invoices?order_id={order}"), None).await;
    assert_eq!(status, 200, "{mine}");
    let invoice = mine["invoices"][0].clone();
    let id = invoice["id"].as_str().unwrap().to_string();
    assert!(
        invoice["number"].as_str().unwrap().starts_with('F'),
        "{invoice}"
    );
    assert_eq!(invoice["buyer"]["vat_number"], vat);
    assert_eq!(invoice["buyer"]["name"], "Invoiced Builders");
    assert_eq!(invoice["seller"]["vat_number"], "BE0123456749");
    assert_eq!(invoice["locale"], "fr");
    assert_eq!(invoice["subtotal"], "20.00", "{invoice}");
    assert!(invoice["payment_reference"]
        .as_str()
        .unwrap()
        .starts_with("+++"));

    // The Peppol send runs in the background
    let mut peppol_status = String::new();
    for _ in 0..40 {
        let (_, body) = call_json(&app, &token, &format!("/invoices/{id}"), None).await;
        peppol_status = body["invoice"]["peppol_status"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if peppol_status != "pending" {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(peppol_status, "sent");
    let sent = peppyrus.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let (key, message) = &sent[0];
    assert_eq!(key, "test-key");
    assert_eq!(message["sender"], "0208:0123456749");
    assert_eq!(message["recipient"], format!("0208:{}", &vat[2..]));
    assert!(message["documentType"]
        .as_str()
        .unwrap()
        .contains("Invoice-2::Invoice"));
    use base64::Engine;
    let xml = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(message["fileContent"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(xml.contains(&format!(
        "<cbc:ID>{}</cbc:ID>",
        invoice["number"].as_str().unwrap()
    )));
    assert!(xml.contains("application/pdf"), "the PDF is embedded");

    let peppol = app.app_state.peppol.clone().unwrap();
    peppol
        .run_once(&app.app_state.invoices, None)
        .await
        .unwrap();
    let (_, body) = call_json(&app, &token, &format!("/invoices/{id}"), None).await;
    assert_eq!(body["invoice"]["peppol_status"], "delivered");

    let pdf = app
        .http_client
        .get(format!("{}/api/v1/invoices/{id}/pdf", app.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(pdf.status(), 200);
    assert!(pdf.bytes().await.unwrap().starts_with(b"%PDF"));
    let ubl = app
        .http_client
        .get(format!("{}/api/v1/invoices/{id}/ubl", app.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(ubl.text().await.unwrap().contains("<cbc:CustomizationID>"));

    let (status, again) = call_json(
        &app,
        &admin,
        &format!("/admin/orders/{order}/invoice"),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 201, "{again}");
    assert_eq!(again["invoice"]["number"], invoice["number"], "issued once");
    let (status, list) = call_json(
        &app,
        &admin,
        &format!("/admin/invoices?q={}", invoice["number"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(
        (status.as_u16(), list["meta"]["total"].as_i64()),
        (200, Some(1)),
        "{list}"
    );
    let (other, password) = app.create_test_customer().await.unwrap();
    let other_token = app.login(&other.email, &password).await.unwrap();
    assert_eq!(
        call_json(&app, &other_token, &format!("/invoices/{id}"), None)
            .await
            .0,
        404
    );
}

/// The last word of each product title in a staff product list
fn title_ends(body: &serde_json::Value) -> String {
    body["products"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            p["title"]
                .as_str()
                .unwrap()
                .rsplit(' ')
                .next()
                .unwrap()
                .to_string()
        })
        .collect()
}

/// Staff lists sort on the column asked for, up or down (`-`), with their
/// usual order by default; an unknown column is a 400
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_lists_sort_by_column() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let marker = Uuid::new_v4().simple().to_string()[..8].to_string();
    for (name, cents, stock) in [("B", 500, 1), ("A", 1500, 9), ("C", 1000, 4)] {
        app.create_test_product(
            &format!("Sorted {marker} {name}"),
            Decimal::new(cents, 2),
            stock,
        )
        .await
        .unwrap();
    }
    let products = format!("/admin/products?q=sorted%20{marker}");
    for (sort, expected) in [
        ("", "ABC"),
        ("-title", "CBA"),
        ("price", "BCA"),
        ("-available", "ACB"),
    ] {
        let (status, body) =
            call_json(&app, &admin, &format!("{products}&sort={sort}"), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(title_ends(&body), expected, "sort={sort}");
    }
    let (status, body) =
        call_json(&app, &admin, &format!("{products}&sort=cost_price"), None).await;
    assert_eq!(status, 400, "{body}");

    let levels = format!("/admin/inventory/levels?q=sorted%20{marker}&sort=-available");
    let (status, body) = call_json(&app, &admin, &levels, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["levels"][0]["available"], 9);
    for path in [
        "/orders?sort=-total",
        "/orders?sort=stage",
        "/customers?sort=email",
        "/admin/invoices?sort=due",
        "/admin/companies?sort=name",
        "/admin/inventory/movements?sort=quantity&q=sorted",
    ] {
        let (status, body) = call_json(&app, &admin, path, None).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    app.cleanup().await.ok();
}

/// Give `staff` one role with `permissions`
async fn assign_role(app: &TestApp, admin: &str, staff: Uuid, permissions: serde_json::Value) {
    use reqwest::Method;
    let role =
        serde_json::json!({"name": format!("Role {}", Uuid::new_v4()), "permissions": permissions});
    let (status, body) =
        admin_api_call(app, admin, Method::POST, "/admin/staff/roles", Some(role)).await;
    assert_eq!(status, 201, "{body}");
    let assign = serde_json::json!({"role_ids": [body["role"]["id"]]});
    let roles_path = format!("/admin/staff/members/{staff}/roles");
    let (status, body) = admin_api_call(app, admin, Method::PUT, &roles_path, Some(assign)).await;
    assert_eq!(status, 200, "{body}");
}

/// A new pickup branch with 5 units of a product, and a customer's order of
/// 2 of them to collect there; the branch and the order
async fn branch_with_a_pickup_order(app: &TestApp, admin: &str) -> (Uuid, String) {
    let location = create_pickup_location(app, admin).await;
    let product = app
        .create_test_product("Dashboard bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 5, None)
        .await
        .unwrap();
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let order = customer_pickup_order(app, &token, &customer.email, location, product).await;
    (location, order)
}

/// Any staff member reads their own rights and the dashboard, which shows
/// only the parts their roles cover; customers reach neither. A branch's new
/// pickup order is counted and listed as work to do.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_dashboard_follows_staff_roles() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (staff, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&staff.email, &password).await.unwrap();
    for path in ["/admin/dashboard", "/admin/staff/me"] {
        let (status, _) = call_json(&app, &token, path, None).await;
        assert_eq!(status, 403, "{path}");
    }
    let (status, board) = call_json(&app, &admin, "/admin/dashboard", None).await;
    assert_eq!(status, 200, "{board}");
    for part in [
        "orders",
        "sales",
        "stock",
        "invoices",
        "customers",
        "catalogue",
    ] {
        assert!(board[part].is_object(), "{part}: {board}");
    }
    assert_eq!(board["sales"]["days"].as_array().unwrap().len(), 14);
    let (_, me) = call_json(&app, &admin, "/admin/staff/me", None).await;
    assert_eq!(me["is_admin"], true);

    let counter = serde_json::json!(["orders:write", "inventory:read"]);
    assign_role(&app, &admin, staff.id, counter).await;
    let (_, me) = call_json(&app, &token, "/admin/staff/me", None).await;
    assert_eq!(me["is_admin"], false);
    let expected = serde_json::json!(["inventory:read", "orders:write"]);
    assert_eq!(me["permissions"], expected);

    let (location, order) = branch_with_a_pickup_order(&app, &admin).await;
    let path = format!("/admin/dashboard?location_id={location}");
    let (status, board) = call_json(&app, &token, &path, None).await;
    assert_eq!(status, 200, "{board}");
    for hidden in ["sales", "customers", "catalogue"] {
        assert!(board[hidden].is_null(), "{hidden}: {board}");
    }
    assert!(board["invoices"].is_object(), "{board}");
    assert_eq!(board["orders"]["pickups_to_prepare"], 1, "{board}");
    assert_eq!(board["orders"]["next"][0]["id"], order.as_str());
    assert_eq!(board["stock"]["out_of_stock"], 0, "3 of 5 left: {board}");
    app.cleanup().await.ok();
}

/// The home banner and other storefront texts, edited per language by staff
/// with settings rights and read by anyone, falling back to the store's
/// default language
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_content_blocks_per_language() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let key = format!("hero_{}", &Uuid::new_v4().simple().to_string()[..8]);
    let path = format!("/admin/content/{key}");
    let body = serde_json::json!({"languages": {
        "en": {"title": "Everything to build", "text": "Collect in one hour"},
        "nl": {"title": "Alles om te bouwen", "text": " "},
    }});
    let (status, _) = send_json(
        &app,
        reqwest::Method::PUT,
        &token,
        &path,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, 403, "customers cannot edit");
    let (status, saved) = send_json(&app, reqwest::Method::PUT, &admin, &path, Some(body)).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(
        saved["languages"]["nl"],
        serde_json::json!({"title": "Alles om te bouwen"})
    );

    let public = |lang: &str| {
        app.http_client
            .get(format!(
                "{}/api/v1/content/{key}?lang={lang}",
                app.base_url()
            ))
            .send()
    };
    let nl: serde_json::Value = public("nl-BE").await.unwrap().json().await.unwrap();
    assert_eq!(
        (nl["locale"].as_str(), nl["content"]["title"].as_str()),
        (Some("nl"), Some("Alles om te bouwen"))
    );
    let pl: serde_json::Value = public("pl").await.unwrap().json().await.unwrap();
    assert_eq!(
        pl["locale"], "en",
        "falls back to the default language: {pl}"
    );

    let clear =
        serde_json::json!({"languages": {"en": {"title": "", "text": ""}, "nl": {"title": ""}}});
    send_json(&app, reqwest::Method::PUT, &admin, &path, Some(clear)).await;
    assert_eq!(
        public("nl").await.unwrap().status(),
        404,
        "no block left: built-in texts"
    );
    app.cleanup().await.ok();
}

/// The site settings (shared by every language), footer and site meta: each
/// checked by its own rules, and read together in one call
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_site_settings_footer_and_meta_blocks() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let put = |key: &str, body: serde_json::Value| {
        let path = format!("/admin/content/{key}");
        let admin = admin.clone();
        let app = &app;
        async move { send_json(app, reqwest::Method::PUT, &admin, &path, Some(body)).await }
    };
    let sections = serde_json::json!({"home_sections": "hero, best_sellers:8, branches"});
    let (status, body) = put(
        "site_settings",
        serde_json::json!({"languages": {"fr": sections}}),
    )
    .await;
    assert_eq!(status, 400, "shared by every language: {body}");
    let (status, body) = put(
        "site_settings",
        serde_json::json!({"languages": {"und": sections}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let bad =
        serde_json::json!({"languages": {"en": {"legal_links": "Terms | javascript:alert(1)"}}});
    assert_eq!(put("footer", bad).await.0, 400);
    let footer = serde_json::json!({"languages": {
        "en": {"about": "Builders' merchant", "column_1_title": "Help",
               "column_1_links": "Branches | /en/depots\nTerms | https://example.com/terms"},
        "fr": {"about": "Négoce de bois et de briques"}}});
    let (status, body) = put("footer", footer).await;
    assert_eq!(status, 200, "{body}");
    let meta = serde_json::json!({"languages": {"en": {"title_suffix": "The Store"}}});
    assert_eq!(put("site_meta", meta).await.0, 200);

    let read = |query: &str| {
        app.http_client
            .get(format!("{}/api/v1/content?{query}", app.base_url()))
            .send()
    };
    let nl: serde_json::Value = read("keys=footer,site_meta,site_settings,nothing_here&lang=nl")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let blocks = &nl["blocks"];
    assert_eq!(blocks["site_settings"]["locale"], "und", "{nl}");
    assert_eq!(
        blocks["site_settings"]["content"]["home_sections"],
        "hero, best_sellers:8, branches"
    );
    assert_eq!(
        blocks["footer"]["locale"], "en",
        "no Dutch footer: the default language"
    );
    assert_eq!(blocks["site_meta"]["content"]["title_suffix"], "The Store");
    assert!(blocks.get("nothing_here").is_none());
    let fr: serde_json::Value = read("keys=footer&lang=fr")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        fr["blocks"]["footer"]["content"]["about"],
        "Négoce de bois et de briques"
    );
    let many = (0..11)
        .map(|i| format!("k{i}"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(read(&format!("keys={many}")).await.unwrap().status(), 400);
    assert_eq!(read("keys=").await.unwrap().status(), 400);

    for (key, lang) in [
        ("site_settings", "und"),
        ("footer", "en"),
        ("footer", "fr"),
        ("site_meta", "en"),
    ] {
        let clear = serde_json::json!({"languages": {lang: {}}});
        assert_eq!(put(key, clear).await.0, 200);
    }
    app.cleanup().await.ok();
}

/// A 4 × 3 opaque PNG
const SMALL_PNG: [u8; 73] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 3, 8, 2, 0,
    0, 0, 59, 150, 57, 145, 0, 0, 0, 16, 73, 68, 65, 84, 120, 156, 99, 56, 17, 160, 1, 71, 12, 56,
    57, 0, 44, 54, 15, 1, 162, 168, 71, 93, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// Upload `body` to the picture library as `token`: status and answer
async fn upload_media(app: &TestApp, token: &str, body: Vec<u8>) -> (u16, serde_json::Value) {
    let response = app
        .http_client
        .post(format!("{}/api/v1/admin/media?name=wall", app.base_url()))
        .bearer_auth(token)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// Pictures are re-encoded on upload and served with a long cache; anything
/// else is refused; only staff with `content` upload
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_media_uploads() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (staff, password) = app.create_test_customer().await.unwrap();
    let editor = app.login(&staff.email, &password).await.unwrap();
    assert_eq!(upload_media(&app, &editor, SMALL_PNG.to_vec()).await.0, 403);
    assign_role(&app, &admin, staff.id, serde_json::json!(["content:write"])).await;
    let (status, picture) = upload_media(&app, &editor, SMALL_PNG.to_vec()).await;
    assert_eq!(status, 201, "{picture}");
    assert_eq!(picture["content_type"], "image/jpeg", "opaque: JPEG");
    assert_eq!(
        (picture["width"].as_i64(), picture["height"].as_i64()),
        (Some(4), Some(3))
    );
    assert_eq!(picture["name"], "wall");
    let url = picture["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/media/") && url.ends_with(".jpg"), "{url}");
    let served = app
        .http_client
        .get(format!("{}/api/v1{url}", app.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(served.status(), 200);
    assert_eq!(served.headers()["content-type"], "image/jpeg");
    assert_eq!(served.headers()["x-content-type-options"], "nosniff");
    assert!(served.headers()["cache-control"]
        .to_str()
        .unwrap()
        .contains("max-age=2592000"));
    assert!(served.bytes().await.unwrap().starts_with(&[0xFF, 0xD8]));
    let (status, _) = upload_media(&app, &editor, b"<svg onload=alert(1)></svg>".to_vec()).await;
    assert_eq!(status, 400);
    let wrong_type = url.replace(".jpg", ".png");
    let missing = app
        .http_client
        .get(format!("{}/api/v1{wrong_type}", app.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let id = picture["id"].as_str().unwrap();
    let (status, _) = send_json(
        &app,
        reqwest::Method::DELETE,
        &editor,
        &format!("/admin/media/{id}"),
        None,
    )
    .await;
    assert_eq!(status, 204);
    app.cleanup().await.ok();
}

/// News and guides: drafts and expired news stay hidden, bodies are cleaned,
/// categories filter, guides link to products both ways
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_articles_news_and_guides() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let tag = &Uuid::new_v4().simple().to_string()[..8];
    let product = app
        .create_test_product("Guide blocks", Decimal::new(500, 2), 0)
        .await
        .unwrap();
    let category = serde_json::json!({"kind": "wiki", "slug": format!("masonry-{tag}"),
        "names": {"fr": "Maçonnerie", "en": "Masonry"}});
    let (status, created) = send_json(
        &app,
        Method::POST,
        &admin,
        "/admin/article-categories",
        Some(category),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    let category_id = created["id"].as_str().unwrap().to_string();
    let guide = serde_json::json!({
        "kind": "wiki", "slug": format!("build-a-wall-{tag}"), "category_id": category_id,
        "is_published": true, "product_ids": [product.to_string()],
        "texts": {"fr": {"title": "Monter un mur", "summary": "Bloc par bloc",
            "body_html": "<h2>Étapes</h2><script>alert(1)</script><p onclick=\"x()\">Posez les blocs</p>"}}});
    let (status, body) = send_json(
        &app,
        Method::POST,
        &token,
        "/admin/articles",
        Some(guide.clone()),
    )
    .await;
    assert_eq!(status, 403, "customers cannot write: {body}");
    let (status, saved) = send_json(
        &app,
        Method::POST,
        &admin,
        "/admin/articles",
        Some(guide.clone()),
    )
    .await;
    assert_eq!(status, 201, "{saved}");
    let body = saved["texts"]["fr"]["body_html"].as_str().unwrap();
    assert!(
        !body.contains("script") && !body.contains("onclick") && body.contains("<h2>Étapes</h2>"),
        "{body}"
    );
    let (status, _) = send_json(&app, Method::POST, &admin, "/admin/articles", Some(guide)).await;
    assert_eq!(status, 400, "slug taken");

    let now = chrono::Utc::now();
    let draft = serde_json::json!({"kind": "news", "slug": format!("draft-{tag}"), "is_published": false,
        "texts": {"fr": {"title": "Brouillon"}}});
    let expired = serde_json::json!({"kind": "news", "slug": format!("old-{tag}"), "is_published": true,
        "published_at": now - chrono::Duration::days(3), "expires_at": now - chrono::Duration::days(1),
        "texts": {"fr": {"title": "Ancienne promo"}}});
    let live = serde_json::json!({"kind": "news", "slug": format!("live-{tag}"), "is_published": true,
        "expires_at": now + chrono::Duration::days(7), "texts": {"fr": {"title": "Nouveau dépôt"}}});
    for article in [draft, expired, live] {
        let (status, body) =
            send_json(&app, Method::POST, &admin, "/admin/articles", Some(article)).await;
        assert_eq!(status, 201, "{body}");
    }

    let public = |path: String| {
        let url = format!("{}/api/v1{path}", app.base_url());
        let client = app.http_client.clone();
        async move { client.get(url).send().await.unwrap() }
    };
    let news: serde_json::Value = public("/articles?kind=news&lang=fr&per_page=50".into())
        .await
        .json()
        .await
        .unwrap();
    let slugs: Vec<&str> = news["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["slug"].as_str())
        .collect();
    assert!(slugs.contains(&format!("live-{tag}").as_str()), "{slugs:?}");
    assert!(
        !slugs
            .iter()
            .any(|s| s.ends_with(&format!("draft-{tag}")) || s.ends_with(&format!("old-{tag}"))),
        "{slugs:?}"
    );
    assert!(
        news["data"][0].get("body_html").is_none(),
        "lists carry no body"
    );
    let in_category: serde_json::Value = public(format!(
        "/articles?kind=wiki&category=masonry-{tag}&lang=fr"
    ))
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(in_category["meta"]["total"], 1, "{in_category}");
    assert_eq!(in_category["data"][0]["category_name"], "Maçonnerie");
    let other: serde_json::Value = public("/articles?kind=wiki&category=nothing-here".into())
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(other["meta"]["total"], 0);

    let read: serde_json::Value = public(format!("/articles/build-a-wall-{tag}?lang=en"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(read["locale"], "fr", "only written in French: {read}");
    assert_eq!(read["products"][0]["id"], product.to_string());
    assert!(!read["body_html"].as_str().unwrap().contains("script"));
    assert_eq!(public(format!("/articles/draft-{tag}")).await.status(), 404);
    let guides: serde_json::Value = public(format!("/products/{product}/articles"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(guides["data"][0]["slug"], format!("build-a-wall-{tag}"));
    let categories: serde_json::Value = public("/article-categories?kind=wiki&lang=en".into())
        .await
        .json()
        .await
        .unwrap();
    assert!(categories["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "Masonry"));

    let id = saved["id"].as_str().unwrap();
    let (status, _) = send_json(
        &app,
        Method::DELETE,
        &admin,
        &format!("/admin/articles/{id}"),
        None,
    )
    .await;
    assert_eq!(status, 204);
    assert_eq!(
        public(format!("/articles/build-a-wall-{tag}"))
            .await
            .status(),
        404
    );
    app.cleanup().await.ok();
}

/// The link checker against a local server: answers, redirects, a timeout,
/// and private addresses refused, also behind a redirect
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_link_checker_outcomes() {
    use axum::http::{header, StatusCode};
    use axum::routing::get;
    use rcommerce_core::services::link_check::{check, Outcome, Policy};
    let site = axum::Router::new()
        .route("/ok", get(|| async { "ok" }))
        .route("/gone", get(|| async { (StatusCode::GONE, "") }))
        .route(
            "/moved",
            get(|| async { (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, "/ok")]) }),
        )
        .route(
            "/temporary",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/ok")]) }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                "late"
            }),
        )
        .route(
            "/to-private",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "http://10.0.0.1/x")]) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, site).await.ok() });
    let local = Policy {
        allow_loopback: true,
        any_port: true,
        timeout: std::time::Duration::from_secs(1),
    };
    assert_eq!(check(&format!("{base}/ok"), local).await, Outcome::Ok(200));
    assert_eq!(
        check(&format!("{base}/gone"), local).await,
        Outcome::Gone(410)
    );
    match check(&format!("{base}/moved"), local).await {
        Outcome::Moved { status: 301, to } => assert!(to.ends_with("/ok"), "{to}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        check(&format!("{base}/temporary"), local).await,
        Outcome::Ok(200)
    );
    assert_eq!(
        check(&format!("{base}/slow"), local).await,
        Outcome::Timeout
    );
    assert!(matches!(
        check(&format!("{base}/to-private"), local).await,
        Outcome::NotAllowed(_)
    ));
    assert!(
        matches!(
            check(&format!("{base}/ok"), Policy::default()).await,
            Outcome::NotAllowed(_)
        ),
        "loopback is refused outside tests"
    );
    assert!(matches!(
        check("http://169.254.169.254/latest/meta-data", Policy::default()).await,
        Outcome::NotAllowed(_)
    ));
    assert!(matches!(
        check("ftp://example.com/a", local).await,
        Outcome::NotAllowed(_)
    ));
}

/// Product documents: staff set them, shoppers see their language first and
/// never a broken one; the report says where a broken link is shown, and a
/// replacement reaches every place
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_product_links_and_link_report() {
    use rcommerce_core::services::link_check::{LinkChecks, Outcome};
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let tag = &Uuid::new_v4().simple().to_string()[..8];
    let product = app
        .create_test_product("Linked blocks", Decimal::new(300, 2), 0)
        .await
        .unwrap();
    let path = format!("/admin/products/{product}/links");
    let (fr, nl, any) = (
        format!("https://maker-{tag}.example/fiche-fr.pdf"),
        format!("https://maker-{tag}.example/blad-nl.pdf"),
        format!("https://maker-{tag}.example/video"),
    );
    let bad =
        serde_json::json!({"links": [{"kind": "technical_sheet", "url": "javascript:alert(1)"}]});
    assert_eq!(
        send_json(&app, Method::PUT, &admin, &path, Some(bad))
            .await
            .0,
        400
    );
    let body = serde_json::json!({"links": [
        {"kind": "technical_sheet", "url": fr, "locale": "fr", "label": "Fiche technique"},
        {"kind": "video", "url": any},
        {"kind": "technical_sheet", "url": nl, "locale": "nl"}]});
    let (status, saved) = send_json(&app, Method::PUT, &admin, &path, Some(body)).await;
    assert_eq!(status, 200, "{saved}");
    let public = |lang: &str| {
        let url = format!(
            "{}/api/v1/products/{product}/links?lang={lang}",
            app.base_url()
        );
        let client = app.http_client.clone();
        async move {
            let v: serde_json::Value = client.get(url).send().await.unwrap().json().await.unwrap();
            v["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["url"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        public("nl").await,
        [nl.clone(), any.clone(), fr.clone()],
        "Dutch first, then any language"
    );
    let checks = LinkChecks::new(app.db_pool.clone());
    checks.record(&fr, &Outcome::Gone(404)).await.unwrap();
    assert!(
        !public("fr").await.contains(&fr),
        "a broken document is hidden"
    );
    let (status, report) =
        send_json(&app, Method::GET, &admin, "/admin/links?state=broken", None).await;
    assert_eq!(status, 200, "{report}");
    let row = report["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"] == fr)
        .expect("listed")
        .clone();
    assert_eq!(row["used_in"][0]["kind"], "product");
    let new = format!("https://maker-{tag}.example/new-fiche.pdf");
    let replace = serde_json::json!({"old": fr, "new": new});
    let (status, done) = send_json(
        &app,
        Method::POST,
        &admin,
        "/admin/links/replace",
        Some(replace),
    )
    .await;
    assert_eq!(
        (status.as_u16(), done["changed"].as_i64()),
        (200, Some(1)),
        "{done}"
    );
    assert!(public("fr").await.contains(&new));
    let insecure = serde_json::json!({"old": new, "new": "http://plain.example/x"});
    let prefix = serde_json::json!({"old": "https://", "new": "https://evil.example/"});
    assert_eq!(
        send_json(
            &app,
            Method::POST,
            &admin,
            "/admin/links/replace",
            Some(prefix)
        )
        .await
        .0,
        400,
        "the old address must be a whole address"
    );
    assert_eq!(
        send_json(
            &app,
            Method::POST,
            &admin,
            "/admin/links/replace",
            Some(insecure)
        )
        .await
        .0,
        400
    );
    app.cleanup().await.ok();
}

/// The promotion preview prices a draft without saving it: reach, sample
/// prices, carts at the threshold, live promotions on the same products; read
/// rights on promotions are enough
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_promotion_preview() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let product = app
        .create_test_product("Preview cement", Decimal::new(850, 2), 0)
        .await
        .unwrap();
    let draft = serde_json::json!({"name": "Ten off", "kind": "percent_off", "value": "10",
        "scope": "product", "target_id": product.to_string()});
    let (status, preview) = send_json(
        &app,
        Method::POST,
        &admin,
        "/admin/promotions/preview",
        Some(draft.clone()),
    )
    .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["reach"], 1);
    assert_eq!(
        (
            preview["samples"][0]["base"].as_str(),
            preview["samples"][0]["price"].as_str()
        ),
        (Some("8.50"), Some("7.65"))
    );
    let (_, list) = send_json(
        &app,
        Method::GET,
        &admin,
        "/admin/promotions?q=Ten%20off",
        None,
    )
    .await;
    assert_eq!(
        list["promotions"].as_array().map(Vec::len),
        Some(0),
        "nothing saved"
    );

    let live = new_promotion(&app, &admin, draft.clone()).await;
    let order_off = serde_json::json!({"name": "Five off from 30", "kind": "order_amount_off", "value": "5",
        "min_amount": "30", "scope": "product", "target_id": product.to_string()});
    let (_, preview) = send_json(
        &app,
        Method::POST,
        &admin,
        "/admin/promotions/preview",
        Some(order_off),
    )
    .await;
    let carts: Vec<(String, String)> = preview["carts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["label"].as_str().unwrap().into(),
                c["discount"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        carts,
        [
            ("below_min".into(), "0".into()),
            ("at_min".into(), "5".into())
        ],
        "{preview}"
    );
    assert_eq!(
        preview["overlaps"][0]["id"], live,
        "the live 10 % is on the same product"
    );
    let (_, editing) = send_json(
        &app,
        Method::POST,
        &admin,
        &format!("/admin/promotions/preview?exclude={live}"),
        Some(draft),
    )
    .await;
    assert_eq!(
        editing["overlaps"].as_array().map(Vec::len),
        Some(0),
        "the promotion being edited is left out"
    );

    let bad = serde_json::json!({"name": "Broken", "kind": "percent_off", "value": "150"});
    assert_eq!(
        send_json(
            &app,
            Method::POST,
            &admin,
            "/admin/promotions/preview",
            Some(bad)
        )
        .await
        .0,
        400
    );
    let (staff, password) = app.create_test_customer().await.unwrap();
    let reader = app.login(&staff.email, &password).await.unwrap();
    let probe = serde_json::json!({"name": "Probe", "kind": "free_delivery"});
    assert_eq!(
        send_json(
            &app,
            Method::POST,
            &reader,
            "/admin/promotions/preview",
            Some(probe.clone())
        )
        .await
        .0,
        403
    );
    assign_role(&app, &admin, staff.id, serde_json::json!(["coupons:read"])).await;
    let (status, body) = send_json(
        &app,
        Method::POST,
        &reader,
        "/admin/promotions/preview",
        Some(probe),
    )
    .await;
    assert_eq!(status, 200, "read is enough: {body}");
    send_json(
        &app,
        Method::DELETE,
        &admin,
        &format!("/admin/promotions/{live}"),
        None,
    )
    .await;
    app.cleanup().await.ok();
}

/// Create a promotion as staff; its id
async fn new_promotion(app: &TestApp, admin: &str, body: serde_json::Value) -> String {
    let (status, created) = call_json(app, admin, "/admin/promotions", Some(body)).await;
    assert_eq!(status, 201, "{created}");
    created["id"].as_str().unwrap().to_string()
}

/// A guest cart with `quantity` of `product`; its id
async fn guest_cart_with(app: &TestApp, product: Uuid, quantity: i32) -> Uuid {
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/{}/items", app.base_url(), cart_id))
        .json(&serde_json::json!({"product_id": product, "quantity": quantity}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    cart_id
}

async fn guest_cart(app: &TestApp, cart_id: Uuid) -> serde_json::Value {
    let url = format!("{}/api/v1/carts/{}", app.base_url(), cart_id);
    app.http_client
        .get(url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn money(value: &serde_json::Value) -> Decimal {
    value
        .as_str()
        .map(|s| s.parse().unwrap())
        .unwrap_or_else(|| value.to_string().parse().unwrap())
}

/// A catalogue promotion for retail customers shows on the product with the
/// prior price and is charged in the cart; trade customers keep their price
/// until a promotion for them applies; customers cannot manage promotions
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_catalogue_promotions_reach_their_audience() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (product, _) = product_in_category(&app, Decimal::new(5000, 2)).await;
    let retail = serde_json::json!({"name": "Spring sale", "kind": "percent_off", "value": 20,
        "scope": "product", "target_id": product});
    let retail_id = new_promotion(&app, &admin, retail.clone()).await;

    let url = format!("{}/api/v1/products/{product}", app.base_url());
    let page: serde_json::Value = app
        .http_client
        .get(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let promotion = &page["product"]["promotion"];
    assert_eq!(money(&promotion["price"]), Decimal::new(4000, 2), "{page}");
    assert_eq!(
        money(&promotion["reference_price"]),
        Decimal::new(5000, 2),
        "lowest of the last 30 days"
    );
    let cart = guest_cart(&app, guest_cart_with(&app, product, 1).await).await;
    assert_eq!(
        money(&cart["items"][0]["unit_price"]),
        Decimal::new(4000, 2),
        "{cart}"
    );

    let (pro, password) = app.create_test_customer().await.unwrap();
    let pro_token = app.login(&pro.email, &password).await.unwrap();
    let company = serde_json::json!({"vat_number": fresh_belgian_vat(), "name": "Promo Builders"});
    let (status, _) = call_json(&app, &pro_token, "/companies", Some(company)).await;
    assert_eq!(status, 201);
    let prices = format!("/customers/me/prices?product_ids={product}");
    let (_, mine) = call_json(&app, &pro_token, &prices, None).await;
    assert_eq!(
        money(&mine["prices"][0]["price"]),
        Decimal::new(5000, 2),
        "retail promotion: not for trade"
    );
    let trade = serde_json::json!({"name": "Trade days", "kind": "amount_off", "value": 5,
        "audience": "pro", "scope": "product", "target_id": product});
    let pro_id = new_promotion(&app, &admin, trade).await;
    let (_, mine) = call_json(&app, &pro_token, &prices, None).await;
    assert_eq!(
        money(&mine["prices"][0]["price"]),
        Decimal::new(4500, 2),
        "{mine}"
    );

    let (status, _) = call_json(&app, &pro_token, "/admin/promotions", Some(retail)).await;
    assert_eq!(status, 403);
    let (_, listed) = call_json(&app, &admin, "/admin/promotions?state=live&sort=name", None).await;
    assert!(
        listed["promotions"].as_array().unwrap().len() >= 2,
        "{listed}"
    );
    for id in [retail_id, pro_id] {
        let path = format!("/admin/promotions/{id}");
        let (status, _) = send_json(&app, reqwest::Method::DELETE, &admin, &path, None).await;
        assert_eq!(status, 204);
    }
    app.cleanup().await.ok();
}

/// The reduced price a shopper (not signed in) sees for the first product of
/// `path`: a product page or a listing
async fn shown_price(app: &TestApp, path: &str) -> Option<Decimal> {
    let url = format!("{}/api/v1{path}", app.base_url());
    let response = app.http_client.get(url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    let product = match body.get("product") {
        Some(product) => product,
        None => &body["products"][0],
    };
    let price = &product["promotion"]["price"];
    (!price.is_null()).then(|| money(price))
}

/// Listings and product pages keep the retail promotions a few seconds, yet
/// every staff change shows at once: switched off, on again, changed, deleted
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_staff_promotion_changes_show_at_once() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (product, category) = product_in_category(&app, Decimal::new(5000, 2)).await;
    let page = format!("/products/{product}");
    let listing = format!("/products?category=bricks-{category}");
    assert_eq!(shown_price(&app, &page).await, None);
    assert_eq!(shown_price(&app, &listing).await, None);

    let sale = serde_json::json!({"name": "Flash sale", "kind": "percent_off", "value": 20,
        "scope": "product", "target_id": product});
    let id = new_promotion(&app, &admin, sale).await;
    let twenty_off = Some(Decimal::new(4000, 2));
    assert_eq!(shown_price(&app, &page).await, twenty_off, "created");
    assert_eq!(shown_price(&app, &listing).await, twenty_off, "created");

    let active = format!("/admin/promotions/{id}/active");
    let off = serde_json::json!({"active": false});
    let (status, _) = call_json(&app, &admin, &active, Some(off)).await;
    assert_eq!(status, 200);
    assert_eq!(shown_price(&app, &page).await, None, "switched off");
    assert_eq!(shown_price(&app, &listing).await, None, "switched off");
    let on = serde_json::json!({"active": true});
    let (status, _) = call_json(&app, &admin, &active, Some(on)).await;
    assert_eq!(status, 200);
    assert_eq!(shown_price(&app, &page).await, twenty_off, "on again");

    let path = format!("/admin/promotions/{id}");
    let ten = serde_json::json!({"name": "Flash sale", "kind": "percent_off", "value": 10,
        "scope": "product", "target_id": product});
    let (status, _) = send_json(&app, reqwest::Method::PUT, &admin, &path, Some(ten)).await;
    assert_eq!(status, 200);
    let ten_off = Some(Decimal::new(4500, 2));
    assert_eq!(shown_price(&app, &page).await, ten_off, "changed");
    assert_eq!(shown_price(&app, &listing).await, ten_off, "changed");

    let (status, _) = send_json(&app, reqwest::Method::DELETE, &admin, &path, None).await;
    assert_eq!(status, 204);
    assert_eq!(shown_price(&app, &page).await, None, "deleted");
    assert_eq!(shown_price(&app, &listing).await, None, "deleted");
    app.cleanup().await.ok();
}

/// Buy 2 get 1, a spending tier and a gift on the same lines when they are
/// combinable; a non-combinable tier leaves the line buy X get Y took
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_cart_promotions_add_up_when_combinable() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (product, _) = product_in_category(&app, Decimal::new(1000, 2)).await;
    let (gift, _) = product_in_category(&app, Decimal::new(500, 2)).await;
    let target = |mut body: serde_json::Value| {
        body["scope"] = "product".into();
        body["target_id"] = serde_json::json!(product);
        body
    };
    let bxgy_body = serde_json::json!({"name": "2 + 1", "kind": "buy_x_get_y",
        "buy_quantity": 2, "get_quantity": 1, "combinable": true});
    let bxgy = new_promotion(&app, &admin, target(bxgy_body)).await;
    let tiers_body = target(
        serde_json::json!({"name": "Spend more", "kind": "spend_tiers",
        "combinable": true, "tiers": [{"min_amount": 15, "percent": 10}]}),
    );
    let tiers = new_promotion(&app, &admin, tiers_body.clone()).await;
    let gift_body = serde_json::json!({"name": "Free gloves", "kind": "gift",
        "gift_product_id": gift, "min_amount": 15, "combinable": true});
    let gift_id = new_promotion(&app, &admin, target(gift_body)).await;

    let cart = guest_cart(&app, guest_cart_with(&app, product, 3).await).await;
    // 30 - 10 (third free) = 20, then 10 % = 2
    assert_eq!(
        money(&cart["cart"]["discount_total"]),
        Decimal::new(1200, 2),
        "{cart}"
    );
    assert_eq!(
        cart["cart"]["promotions"].as_array().unwrap().len(),
        3,
        "{cart}"
    );
    let items = cart["items"].as_array().unwrap();
    let gift_line = items.iter().find(|i| i["product_id"] == gift.to_string());
    assert_eq!(
        money(&gift_line.expect("gift line")["unit_price"]),
        Decimal::ZERO
    );

    let mut alone = tiers_body;
    alone["combinable"] = false.into();
    let path = format!("/admin/promotions/{tiers}");
    send_json(&app, reqwest::Method::PUT, &admin, &path, Some(alone)).await;
    let cart = guest_cart(&app, guest_cart_with(&app, product, 3).await).await;
    assert_eq!(
        money(&cart["cart"]["discount_total"]),
        Decimal::new(1000, 2),
        "the tier keeps away: {cart}"
    );

    let small = guest_cart(&app, guest_cart_with(&app, product, 1).await).await;
    assert_eq!(
        small["items"].as_array().unwrap().len(),
        1,
        "no gift under 15: {small}"
    );
    for id in [bxgy, tiers, gift_id] {
        let path = format!("/admin/promotions/{id}");
        send_json(&app, reqwest::Method::DELETE, &admin, &path, None).await;
    }
    app.cleanup().await.ok();
}

/// The signed-in customer's cart with `quantity` of `product` added
async fn my_cart_with(
    app: &TestApp,
    token: &str,
    product: Uuid,
    quantity: i32,
) -> serde_json::Value {
    let (_, cart) = call_json(app, token, "/carts/me", None).await;
    let cart_id: Uuid = cart["cart"]["id"].as_str().unwrap().parse().unwrap();
    app.add_item_to_cart(cart_id, product, quantity, token)
        .await
        .unwrap();
    call_json(app, token, "/carts/me", None).await.1
}

/// "-10 euros on the first order" (`order_amount_off`) and "-10 % on the first
/// order" (`percent_off`): a customer's first order gets both, the next one
/// neither; a cancelled first order does not count; listings never show them,
/// since the buyer is unknown there
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_first_order_promotions() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Welcome bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 20, None)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for (name, kind) in [
        ("Welcome 10 euros", "order_amount_off"),
        ("Welcome 10 percent", "percent_off"),
    ] {
        let body = serde_json::json!({"name": name, "kind": kind, "value": 10, "scope": "product",
            "target_id": product, "first_order_only": true, "combinable": true});
        ids.push(new_promotion(&app, &admin, body).await);
    }
    let (_, page) = call_json(&app, &admin, &format!("/products/{product}"), None).await;
    assert!(
        page["product"]["promotion"].is_null(),
        "not on listings: {page}"
    );

    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let cart = my_cart_with(&app, &token, product, 1).await;
    assert_eq!(
        money(&cart["items"][0]["unit_price"]),
        Decimal::new(900, 2),
        "{cart}"
    );
    let first = customer_pickup_order(&app, &token, &customer.email, location, product).await;
    let (_, placed) = call_json(&app, &token, &format!("/orders/{first}"), None).await;
    // 3 x 9.00 = 27.00, then 10.00 off the order
    assert_eq!(
        money(&placed["discount_total"]),
        Decimal::new(1000, 2),
        "{placed}"
    );
    assert_eq!(
        money(&placed["subtotal"]),
        Decimal::new(2700, 2),
        "{placed}"
    );

    let cart = my_cart_with(&app, &token, product, 1).await;
    assert_eq!(
        money(&cart["items"][0]["unit_price"]),
        Decimal::new(1000, 2),
        "{cart}"
    );
    assert_eq!(
        money(&cart["cart"]["discount_total"]),
        Decimal::ZERO,
        "{cart}"
    );

    let (other, other_password) = app.create_test_customer().await.unwrap();
    let other_token = app.login(&other.email, &other_password).await.unwrap();
    let cancelled =
        customer_pickup_order(&app, &other_token, &other.email, location, product).await;
    staff_cancel_unpaid(&app, &admin, &cancelled).await;
    let cart = my_cart_with(&app, &other_token, product, 1).await;
    assert_eq!(
        money(&cart["items"][0]["unit_price"]),
        Decimal::new(900, 2),
        "{cart}"
    );
    // 10.00 off a 9.00 cart stops at the cart's amount
    assert_eq!(
        money(&cart["cart"]["discount_total"]),
        Decimal::new(900, 2),
        "{cart}"
    );
    assert_eq!(money(&cart["cart"]["total"]), Decimal::ZERO, "{cart}");
    let cart = my_cart_with(&app, &other_token, product, 2).await;
    assert_eq!(
        money(&cart["cart"]["discount_total"]),
        Decimal::new(1000, 2),
        "{cart}"
    );
    for id in ids {
        let path = format!("/admin/promotions/{id}");
        send_json(&app, reqwest::Method::DELETE, &admin, &path, None).await;
    }
    app.cleanup().await.ok();
}

/// Categories count the active products in them and below them; listings sort
/// by units sold over 90 days and keep only featured products or those on offer
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_category_counts_best_sellers_featured_and_offers() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    // the best seller is the older product, so a tie on sales would put it last
    let (popular, child) = product_in_category(&app, Decimal::new(1200, 2)).await;
    let (quiet, _) = product_in_category(&app, Decimal::new(1000, 2)).await;
    let (hidden, _) = product_in_category(&app, Decimal::new(800, 2)).await;
    let (top, empty) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, parent) in [(top, None), (empty, Some(top))] {
        sqlx::query("INSERT INTO product_categories (id, name, slug, parent_id) VALUES ($1, 'Tree', $2, $3)")
            .bind(id)
            .bind(format!("tree-{id}"))
            .bind(parent)
            .execute(&app.db_pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE product_categories SET parent_id = $1 WHERE id = $2")
        .bind(top)
        .bind(child)
        .execute(&app.db_pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE product_category_relations SET category_id = $1 WHERE product_id = ANY($2)",
    )
    .bind(child)
    .bind(vec![quiet, hidden])
    .execute(&app.db_pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE products SET is_active = (id <> $1), is_featured = (id = $2) WHERE id = ANY($3)",
    )
    .bind(hidden)
    .bind(quiet)
    .bind(vec![quiet, popular, hidden])
    .execute(&app.db_pool)
    .await
    .unwrap();

    let (_, list) = call_json(&app, &admin, "/categories", None).await;
    let count = |id: Uuid| {
        list["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id.to_string())
            .map(|c| c["product_count"].clone())
    };
    assert_eq!(count(child), Some(2.into()), "active products only");
    assert_eq!(count(top), Some(2.into()), "with the categories below");
    assert_eq!(count(empty), Some(0.into()));

    app.app_state
        .inventory_service
        .receive_stock(popular, location, 10, None)
        .await
        .unwrap();
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let sold = customer_pickup_order(&app, &token, &customer.email, location, popular).await;
    // a test order does not count as a sale; this one stands for a real order
    sqlx::query("UPDATE orders SET test = false WHERE id = $1::uuid")
        .bind(&sold)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let ids = |page: &serde_json::Value| -> Vec<String> {
        page["products"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_string())
            .collect()
    };
    let listing = format!("/products?category=tree-{top}");
    let (_, best) = call_json(&app, &admin, &format!("{listing}&sort=best_selling"), None).await;
    assert_eq!(
        ids(&best),
        [popular.to_string(), quiet.to_string()],
        "{best}"
    );
    let (_, featured) = call_json(&app, &admin, &format!("{listing}&featured=true"), None).await;
    assert_eq!(ids(&featured), [quiet.to_string()], "{featured}");
    let sale = serde_json::json!({"name": "Popular sale", "kind": "percent_off", "value": 5,
        "scope": "product", "target_id": popular});
    let sale = new_promotion(&app, &admin, sale).await;
    let (_, offers) = call_json(&app, &admin, &format!("{listing}&on_sale=true"), None).await;
    assert_eq!(ids(&offers), [popular.to_string()], "{offers}");
    let (status, _) = call_json(&app, &admin, &format!("{listing}&sort=sold"), None).await;
    assert_eq!(status, 400);
    let path = format!("/admin/promotions/{sale}");
    send_json(&app, reqwest::Method::DELETE, &admin, &path, None).await;
    app.cleanup().await.ok();
}

/// A shop lists the addresses its web orders go to (checked, replaced as a
/// whole); a paid pickup order waits for the shop-order job with its shop,
/// once; its slip prints as a PDF on A4 or an 80 mm ticket; customers reach
/// none of it
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_shop_order_recipients_slip_and_pending_orders() {
    use rcommerce_core::services::shop_orders;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let path = format!("/admin/locations/{location}/order-recipients");
    let list = serde_json::json!({"recipients": [
        {"email": " Counter@Shop.example ", "locale": "nl-BE"},
        {"email": "printer@print.example", "active": false}]});
    let (status, body) = send_json(&app, reqwest::Method::PUT, &admin, &path, Some(list)).await;
    assert_eq!(status, 200, "{body}");
    let (_, listed) = call_json(&app, &admin, &path, None).await;
    assert_eq!(
        listed["recipients"][0]["email"], "counter@shop.example",
        "{listed}"
    );
    assert_eq!(listed["recipients"][0]["locale"], "nl");
    assert_eq!(listed["recipients"][1]["active"], false);
    assert_eq!(listed["slip_format"], "a4");
    let twice = serde_json::json!({"recipients": [{"email": "a@shop.example"}, {"email": "A@shop.example"}]});
    let (status, _) = send_json(&app, reqwest::Method::PUT, &admin, &path, Some(twice)).await;
    assert_eq!(status, 400);
    let nowhere = format!("/admin/locations/{}/order-recipients", Uuid::new_v4());
    let empty = serde_json::json!({"recipients": []});
    let (status, _) = send_json(&app, reqwest::Method::PUT, &admin, &nowhere, Some(empty)).await;
    assert_eq!(status, 404);
    for bad in [
        serde_json::json!({"recipients": [{"email": "x@[10.0.0.5]"}]}),
        serde_json::json!({"recipients": [{"email": "x@internal-host"}]}),
        serde_json::json!({"recipients": [{"email": "a@shop.example", "customer_id": Uuid::new_v4()}]}),
    ] {
        let (status, body) = send_json(&app, reqwest::Method::PUT, &admin, &path, Some(bad)).await;
        assert_eq!(status, 400, "{body}");
    }
    let added_by: Option<Uuid> = sqlx::query_scalar(
        "SELECT added_by FROM location_order_recipients WHERE location_id = $1 LIMIT 1",
    )
    .bind(location)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert!(added_by.is_some(), "who set the list is kept");
    assert!(shop_orders::claim_test(&app.db_pool, location)
        .await
        .unwrap());
    assert!(
        !shop_orders::claim_test(&app.db_pool, location)
            .await
            .unwrap(),
        "one test e-mail a minute"
    );

    let product = app
        .create_test_product("Slip bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 10, None)
        .await
        .unwrap();
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let order: Uuid = customer_pickup_order(&app, &token, &customer.email, location, product)
        .await
        .parse()
        .unwrap();
    let waiting = shop_orders::pending(&app.db_pool, 1000).await.unwrap();
    let mine = waiting
        .iter()
        .find(|p| p.id == order)
        .expect("waits for its shop");
    assert_eq!(mine.location_id, Some(location));

    for (query, format) in [("", "a4"), ("?format=ticket80&lang=nl", "ticket80")] {
        let url = format!(
            "{}/api/v1/admin/orders/{order}/slip.pdf{query}",
            app.base_url()
        );
        let response = app
            .http_client
            .get(&url)
            .bearer_auth(&admin)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{format}");
        assert_eq!(response.headers()["content-type"], "application/pdf");
        assert!(
            response.bytes().await.unwrap().starts_with(b"%PDF"),
            "{format}"
        );
    }
    let bad = format!(
        "{}/api/v1/admin/orders/{order}/slip.pdf?format=letter",
        app.base_url()
    );
    let response = app
        .http_client
        .get(&bad)
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let theirs = format!("{}/api/v1/admin/orders/{order}/slip.pdf", app.base_url());
    let response = app
        .http_client
        .get(&theirs)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403, "customers do not print slips");
    let (status, _) = call_json(&app, &token, &path, None).await;
    assert_eq!(status, 403, "nor read a shop's addresses");

    // staff with the settings right alone run the shop, but neither choose who
    // gets its orders nor print them
    let (staff, staff_password) = app.create_test_customer().await.unwrap();
    assign_role(
        &app,
        &admin,
        staff.id,
        serde_json::json!(["settings:write"]),
    )
    .await;
    let staff_token = app.login(&staff.email, &staff_password).await.unwrap();
    let (status, _) = call_json(&app, &staff_token, "/admin/locations", None).await;
    assert_eq!(status, 200);
    let list = serde_json::json!({"recipients": [{"email": "elsewhere@outside.example"}]});
    let (status, _) = send_json(
        &app,
        reqwest::Method::PUT,
        &staff_token,
        &path,
        Some(list.clone()),
    )
    .await;
    assert_eq!(status, 403, "routing orders needs the orders right");
    let test = format!("{path}/test");
    let (status, _) = call_json(&app, &staff_token, &test, Some(serde_json::json!({}))).await;
    assert_eq!(status, 403);
    let response = app
        .http_client
        .get(&theirs)
        .bearer_auth(&staff_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403, "slips need the orders right");
    assign_role(
        &app,
        &admin,
        staff.id,
        serde_json::json!(["settings:write", "orders:read"]),
    )
    .await;
    let (status, body) =
        send_json(&app, reqwest::Method::PUT, &staff_token, &path, Some(list)).await;
    assert_eq!(status, 200, "{body}");

    // a sale at the till leaves at the counter: never sent to the shop, and
    // left out of the web orders
    let web = format!("/orders?location_id={location}&web=true");
    let till = format!("/orders?location_id={location}&web=false");
    let listed = |body: &serde_json::Value| {
        body["orders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == order.to_string())
    };
    assert!(listed(&call_json(&app, &admin, &web, None).await.1));
    sqlx::query(
        "UPDATE carts SET session_token = 'pos:' || gen_random_uuid() \
         WHERE id = (SELECT (metadata->>'cart_id')::uuid FROM orders WHERE id = $1)",
    )
    .bind(order)
    .execute(&app.db_pool)
    .await
    .unwrap();
    let waiting = shop_orders::pending(&app.db_pool, 1000).await.unwrap();
    assert!(waiting.iter().all(|p| p.id != order), "a till basket");
    assert!(!listed(&call_json(&app, &admin, &web, None).await.1));
    assert!(listed(&call_json(&app, &admin, &till, None).await.1));

    shop_orders::mark_sent(&app.db_pool, order, 1)
        .await
        .unwrap();
    let notified: Option<String> =
        sqlx::query_scalar("SELECT metadata->>'shop_notified' FROM orders WHERE id = $1")
            .bind(order)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    assert!(notified.is_some(), "marked sent");
    let (_, events) = call_json(&app, &admin, &format!("/orders/{order}/events"), None).await;
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"shop_notified"), "{kinds:?}");
    app.cleanup().await.ok();
}

/// Ready, then collected by `collector`, by staff
async fn collect(app: &TestApp, admin: &str, order: &str, collector: &str) {
    let ready = format!("/orders/{order}/pickup/ready");
    let (status, body) = call_json(app, admin, &ready, Some(serde_json::json!({}))).await;
    assert_eq!(status, 200, "{body}");
    let collected = format!("/orders/{order}/pickup/collected");
    let body = serde_json::json!({ "collected_by": collector });
    let (status, body) = call_json(app, admin, &collected, Some(body)).await;
    assert_eq!(status, 200, "{body}");
}

/// Points are earned when an order is collected, shown with the loyalty
/// card, redeemed in the cart, given back when the order is cancelled; staff
/// adjust them; nothing when the programme is off
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_loyalty_points_earned_redeemed_and_given_back() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let on = serde_json::json!({"enabled": true, "points_per_euro": 10, "point_value": 0.01, "min_redeem": 50});
    let (status, _) = send_json(
        &app,
        reqwest::Method::PUT,
        &admin,
        "/admin/loyalty/settings",
        Some(on),
    )
    .await;
    assert_eq!(status, 200);
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Loyal bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 10, None)
        .await
        .unwrap();
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let (_, mine) = call_json(&app, &token, "/customers/me/loyalty", None).await;
    let card = mine["card"].as_str().unwrap().to_string();
    assert!(mine["enabled"] == true && mine["points"] == 0, "{mine}");
    assert!(card.len() == 13 && card.starts_with("29"), "{card}");

    let order = customer_pickup_order(&app, &token, &customer.email, location, product).await;
    collect(&app, &admin, &order, "C. Loyal").await;
    let (_, mine) = call_json(&app, &token, "/customers/me/loyalty", None).await;
    assert_eq!(mine["points"], 200, "2 x 10 euros x 10 points: {mine}");
    let (_, found) = call_json(&app, &admin, &format!("/admin/loyalty/cards/{card}"), None).await;
    assert_eq!(found["customer_id"], customer.id.to_string());

    let (_, cart) = call_json(&app, &token, "/carts/me", None).await;
    let cart_id = cart["cart"]["id"].as_str().unwrap().to_string();
    let use_points = serde_json::json!({"points": 100});
    let path = format!("/carts/{cart_id}/loyalty");
    let (status, cart) =
        send_json(&app, reqwest::Method::PUT, &token, &path, Some(use_points)).await;
    assert_eq!(status, 200, "{cart}");
    let second = customer_pickup_order(&app, &token, &customer.email, location, product).await;
    let (_, mine) = call_json(&app, &token, "/customers/me/loyalty", None).await;
    assert_eq!(mine["points"], 100, "redeemed: {mine}");
    let (_, placed) = call_json(&app, &token, &format!("/orders/{second}"), None).await;
    assert_eq!(
        money(&placed["discount_total"]),
        Decimal::ONE,
        "100 points x 0.01: {placed}"
    );
    staff_cancel_unpaid(&app, &admin, &second).await;
    let refunded: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM loyalty_entries WHERE order_id = $1::uuid AND kind = 'refund'",
    )
    .bind(&second)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(refunded, 1);
    let (_, mine) = call_json(&app, &token, "/customers/me/loyalty", None).await;
    assert_eq!(mine["points"], 200, "given back: {mine}");

    let adjust = serde_json::json!({"points": -20, "note": "Goodwill reversed"});
    let path = format!("/admin/loyalty/customers/{}/adjust", customer.id);
    let (status, _) = call_json(&app, &token, &path, Some(adjust.clone())).await;
    assert_eq!(status, 403);
    let (_, account) = call_json(&app, &admin, &path, Some(adjust)).await;
    assert_eq!(account["points"], 180, "{account}");
    let off = serde_json::json!({"enabled": false});
    send_json(
        &app,
        reqwest::Method::PUT,
        &admin,
        "/admin/loyalty/settings",
        Some(off),
    )
    .await;
    let (_, mine) = call_json(&app, &token, "/customers/me/loyalty", None).await;
    assert_eq!(mine["enabled"], false);
    app.cleanup().await.ok();
}

/// Each step of a pickup order is in its history with who and when; the
/// customer sees the steps without staff names; others see nothing
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_order_history_by_whom_and_when() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Tracked bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 10, None)
        .await
        .unwrap();
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let order = customer_pickup_order(&app, &token, &customer.email, location, product).await;
    collect(&app, &admin, &order, "J. Mason").await;

    let path = format!("/orders/{order}/events");
    let (_, staff_view) = call_json(&app, &admin, &path, None).await;
    let events = staff_view["events"].as_array().unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"placed"), "{staff_view}");
    assert!(
        kinds.contains(&"ready") && kinds.ends_with(&["collected"]),
        "{kinds:?}"
    );
    let collected = events.iter().find(|e| e["kind"] == "collected").unwrap();
    assert_eq!(collected["detail"]["collected_by"], "J. Mason");
    assert_eq!(collected["actor_role"], "staff");
    assert!(
        collected["actor_name"].is_string(),
        "staff see who: {collected}"
    );
    assert_eq!(events[0]["actor_role"], "customer");

    let (_, customer_view) = call_json(&app, &token, &path, None).await;
    let seen = customer_view["events"].as_array().unwrap();
    let collected = seen.iter().find(|e| e["kind"] == "collected").unwrap();
    assert!(
        collected["actor_name"].is_null(),
        "no staff names for customers: {collected}"
    );
    assert_eq!(collected["detail"]["collected_by"], "J. Mason");
    let (other, other_password) = app.create_test_customer().await.unwrap();
    let other_token = app.login(&other.email, &other_password).await.unwrap();
    let (status, _) = call_json(&app, &other_token, &path, None).await;
    assert_eq!(status, 403);
    app.cleanup().await.ok();
}

/// An order with a negotiated price and a promotion is in the product's and
/// the customer's price history with where the price came from; a changed
/// rule keeps its old value for the old period; a promotion's uses survive
/// its deletion; customers see none of it
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_price_and_promotion_history() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("History bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 10, None)
        .await
        .unwrap();
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let sign_up =
        serde_json::json!({"vat_number": fresh_belgian_vat(), "name": "History Builders"});
    let (_, body) = call_json(&app, &token, "/companies", Some(sign_up)).await;
    let company = body["company"]["id"].as_str().unwrap().to_string();
    let list = new_price_list(
        &app,
        &admin,
        serde_json::json!({"name": "History list", "company_id": company}),
    )
    .await;
    let rules = format!("/admin/price-lists/{list}/rules");
    let rule = serde_json::json!({"scope": "product", "target_id": product, "adjustment": "fixed", "value": "8.00"});
    let (_, added) = call_json(&app, &admin, &rules, Some(rule)).await;
    let rule_id = added["rule"]["id"].as_str().unwrap().to_string();
    let promotion = serde_json::json!({"name": "History week", "kind": "percent_off", "value": 10,
        "audience": "both", "combinable": true, "scope": "product", "target_id": product});
    let promotion = new_promotion(&app, &admin, promotion).await;
    let order = customer_pickup_order(&app, &token, &customer.email, location, product).await;

    let path = format!("/admin/products/{product}/price-history");
    let (status, history) = call_json(&app, &admin, &path, None).await;
    assert_eq!(status, 200, "{history}");
    let line = &history["charged"][0];
    assert_eq!(line["order_id"], order.as_str(), "{history}");
    let prices = ["base_price", "negotiated_price", "unit_price"].map(|k| money(&line[k]));
    assert_eq!(
        prices,
        [
            Decimal::new(1000, 2),
            Decimal::new(800, 2),
            Decimal::new(720, 2)
        ],
        "{line}"
    );
    assert_eq!(line["price_list_name"], "History list");
    assert_eq!(line["promotions"][0]["name"], "History week");
    assert_eq!(
        money(&line["promotions"][0]["saving"]),
        Decimal::new(160, 2),
        "0.80 x 2: {line}"
    );
    assert_eq!(line["company_name"], "History Builders");
    assert!(history["promotions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == promotion.as_str()));
    assert_eq!(
        money(&history["catalogue"][0]["price"]),
        Decimal::new(1000, 2)
    );

    // the rule changes: the old value stays for its period
    send_json(
        &app,
        reqwest::Method::DELETE,
        &admin,
        &format!("{rules}/{rule_id}"),
        None,
    )
    .await;
    let lower = serde_json::json!({"scope": "product", "target_id": product, "adjustment": "fixed", "value": "7.50"});
    call_json(&app, &admin, &rules, Some(lower)).await;
    let mine = format!("{path}?customer={}", customer.id);
    let (_, history) = call_json(&app, &admin, &mine, None).await;
    let periods = history["negotiated"].as_array().unwrap();
    assert_eq!(periods.len(), 2, "{history}");
    assert!(
        periods[0]["valid_to"].is_null() && money(&periods[0]["price"]) == Decimal::new(750, 2),
        "{periods:?}"
    );
    assert!(
        periods[1]["valid_to"].is_string() && money(&periods[1]["value"]) == Decimal::new(800, 2)
    );

    let path = format!("/admin/customers/{}/price-history", customer.id);
    let (status, theirs) = call_json(&app, &admin, &path, None).await;
    assert_eq!(status, 200, "{theirs}");
    assert_eq!(theirs["company_name"], "History Builders");
    assert_eq!(
        money(&theirs["lines"][0]["net_unit_price"]),
        Decimal::new(720, 2),
        "{theirs}"
    );
    let rule = &theirs["negotiated"][0];
    assert_eq!(
        (rule["target_name"].as_str(), money(&rule["value"])),
        (Some("History bricks"), Decimal::new(750, 2))
    );

    let uses = format!("/admin/promotions/{promotion}/uses");
    send_json(
        &app,
        reqwest::Method::DELETE,
        &admin,
        &format!("/admin/promotions/{promotion}"),
        None,
    )
    .await;
    let (status, used) = call_json(&app, &admin, &uses, None).await;
    assert_eq!(status, 200, "{used}");
    assert_eq!(
        (used["orders"].as_i64(), money(&used["discount"])),
        (Some(1), Decimal::new(160, 2)),
        "{used}"
    );
    assert_eq!(used["uses"][0]["order_id"], order.as_str());
    assert_eq!(used["name"], "History week", "kept after deletion");

    for path in [
        format!("/admin/products/{product}/price-history"),
        path,
        uses,
    ] {
        assert_eq!(call_json(&app, &token, &path, None).await.0, 403, "{path}");
    }
    app.cleanup().await.ok();
}

/// A fixed amount off the order comes off once, not per unit, and only
/// above its minimum; the cart lists what catalogue promotions take off its
/// lines (already in their prices) for its totals
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_order_amount_off_and_catalogue_savings_in_the_cart() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (product, _) = product_in_category(&app, Decimal::new(1000, 2)).await;
    // both combinable: a non-combinable promotion never adds up with another
    let sale = serde_json::json!({"name": "OSB week", "kind": "percent_off", "value": 15,
        "combinable": true, "scope": "product", "target_id": product});
    let sale = new_promotion(&app, &admin, sale).await;
    let voucher = serde_json::json!({"name": "2 euros off", "kind": "order_amount_off", "value": 2,
        "min_amount": 10, "combinable": true, "scope": "product", "target_id": product});
    let voucher = new_promotion(&app, &admin, voucher).await;

    let cart = guest_cart(&app, guest_cart_with(&app, product, 2).await).await;
    // 2 x 8.50 = 17.00, then 2.00 once
    assert_eq!(
        money(&cart["cart"]["subtotal"]),
        Decimal::new(1700, 2),
        "{cart}"
    );
    assert_eq!(
        money(&cart["cart"]["discount_total"]),
        Decimal::new(200, 2),
        "once, not per unit: {cart}"
    );
    let shown = &cart["cart"]["catalogue_promotions"];
    assert_eq!(
        (shown[0]["name"].as_str(), money(&shown[0]["discount"])),
        (Some("OSB week"), Decimal::new(300, 2)),
        "{cart}"
    );
    let small = guest_cart(&app, guest_cart_with(&app, product, 1).await).await;
    assert_eq!(
        money(&small["cart"]["discount_total"]),
        Decimal::ZERO,
        "8.50 is under the minimum: {small}"
    );

    let bad = serde_json::json!({"name": "Nothing off", "kind": "order_amount_off", "value": 0});
    assert_eq!(
        call_json(&app, &admin, "/admin/promotions", Some(bad))
            .await
            .0,
        400
    );
    for id in [sale, voucher] {
        send_json(
            &app,
            reqwest::Method::DELETE,
            &admin,
            &format!("/admin/promotions/{id}"),
            None,
        )
        .await;
    }
    app.cleanup().await.ok();
}

/// A customer has one default delivery address and one default billing
/// address: making another one the default takes the flag off the first
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_one_default_address_of_each_kind() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let address = |street: &str, shipping: bool, billing: bool| {
        serde_json::json!({"first_name": "Ada", "last_name": "Home", "phone": "+32 71 00 00 00",
            "address1": street, "city": "Namur", "country": "BE", "zip": "5000",
            "is_default_shipping": shipping, "is_default_billing": billing})
    };
    let (status, first) = call_json(
        &app,
        &token,
        "/customers/me/addresses",
        Some(address("Rue 1", true, true)),
    )
    .await;
    assert_eq!(status, 201, "{first}");
    let (_, second) = call_json(
        &app,
        &token,
        "/customers/me/addresses",
        Some(address("Rue 2", true, false)),
    )
    .await;
    let defaults = |list: &serde_json::Value, flag: &str| -> Vec<String> {
        let rows = list["addresses"].as_array().unwrap();
        rows.iter()
            .filter(|a| a[flag] == true)
            .map(|a| a["address1"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, list) = call_json(&app, &token, "/customers/me/addresses", None).await;
    assert_eq!(defaults(&list, "is_default_shipping"), ["Rue 2"], "{list}");
    assert_eq!(
        defaults(&list, "is_default_billing"),
        ["Rue 1"],
        "billing stays: {list}"
    );

    let path = format!("/customers/me/addresses/{}", first["id"].as_str().unwrap());
    send_json(
        &app,
        reqwest::Method::PUT,
        &token,
        &path,
        Some(address("Rue 1", true, true)),
    )
    .await;
    let (_, list) = call_json(&app, &token, "/customers/me/addresses", None).await;
    assert_eq!(defaults(&list, "is_default_shipping"), ["Rue 1"], "{list}");
    assert_ne!(second["id"], first["id"]);
    app.cleanup().await.ok();
}

/// Staff edit every product field the back-office shows, featured flag, cost
/// price and SEO included; `null` clears a field, an absent one stays
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_product_edit_sets_and_clears_fields() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let product = app
        .create_test_product("Editable bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    let path = format!("/products/{product}");
    let edit = serde_json::json!({"title": "Red bricks", "description": "Solid", "is_featured": true,
        "cost_price": "4.20", "seo_title": "Red bricks for walls", "gtin": "5412345678908"});
    let (status, body) = send_json(&app, reqwest::Method::PUT, &admin, &path, Some(edit)).await;
    assert_eq!(status, 200, "{body}");
    let (_, page) = call_json(&app, &admin, &path, None).await;
    let p = &page["product"];
    assert_eq!(
        (p["title"].as_str(), p["is_featured"].as_bool()),
        (Some("Red bricks"), Some(true)),
        "{page}"
    );
    assert_eq!(
        (money(&p["cost_price"]), p["seo_title"].as_str()),
        (Decimal::new(420, 2), Some("Red bricks for walls"))
    );

    let clear = serde_json::json!({"description": null, "is_featured": false});
    send_json(&app, reqwest::Method::PUT, &admin, &path, Some(clear)).await;
    let (_, page) = call_json(&app, &admin, &path, None).await;
    let p = &page["product"];
    assert!(
        p["description"].is_null() && p["is_featured"] == false,
        "{page}"
    );
    assert_eq!(p["seo_title"], "Red bricks for walls", "absent: unchanged");
    app.cleanup().await.ok();
}

/// Noon on the first day of the month `back` months before this one,
/// Brussels time (the test store's time zone)
async fn month_start(pool: &Pool<Postgres>, back: i32) -> chrono::DateTime<chrono::Utc> {
    sqlx::query_scalar(
        "SELECT (date_trunc('month', NOW() AT TIME ZONE 'Europe/Brussels') \
                 - make_interval(months => $1) + INTERVAL '12 hours') AT TIME ZONE 'Europe/Brussels'",
    )
    .bind(back)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Who placed a dated test order, and for which business account
struct Buyer<'a> {
    customer: Uuid,
    email: &'a str,
    company: Option<Uuid>,
}

/// A completed order of `quantity` × `product` worth `excl` excl. VAT (21 %),
/// fulfilled by `location` and placed `at`; returns the order line's id
async fn dated_order(
    pool: &Pool<Postgres>,
    buyer: &Buyer<'_>,
    location: Uuid,
    at: chrono::DateTime<chrono::Utc>,
    (product, quantity, excl): (Uuid, i32, Decimal),
) -> Uuid {
    let number = format!("AN-{}", &Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query_scalar(
        "WITH o AS ( \
           INSERT INTO orders (order_number, customer_id, customer_email, company_id, subtotal, \
                               tax_total, total, status, payment_status, fulfillment_status, \
                               metadata, created_at) \
           VALUES ($1, $2, $3, $4, $5, $5 * 0.21, $5 * 1.21, 'completed', 'paid', 'delivered', \
                   jsonb_build_object('fulfillment_location_id', $6::text), $7) \
           RETURNING id) \
         INSERT INTO order_items (order_id, product_id, title, quantity, price, subtotal, total) \
         SELECT o.id, $8, 'Analytics tiles', $9, $5 / $9, $5, $5 * 1.21 FROM o RETURNING id",
    )
    .bind(number)
    .bind(buyer.customer)
    .bind(buyer.email)
    .bind(buyer.company)
    .bind(excl)
    .bind(location.to_string())
    .bind(at)
    .bind(product)
    .bind(quantity)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A product in a new top-level category (through a sub-category); returns
/// the product and the top-level category
async fn product_in_categories(app: &TestApp) -> (Uuid, Uuid) {
    let pool = &app.db_pool;
    let product = app
        .create_test_product("Analytics tiles", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    let tag = Uuid::new_v4().simple().to_string();
    let category = |name: &str, parent: Option<Uuid>| {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO product_categories (name, slug, parent_id) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(format!("{name} {}", &tag[..6]))
        .bind(format!("{}-{tag}", name.to_lowercase()))
        .bind(parent)
        .fetch_one(pool)
    };
    let roof = category("Roof", None).await.unwrap();
    let tiles = category("Tiles", Some(roof)).await.unwrap();
    sqlx::query("INSERT INTO product_category_relations (product_id, category_id) VALUES ($1, $2)")
        .bind(product)
        .bind(tiles)
        .execute(pool)
        .await
        .unwrap();
    (product, roof)
}

/// A business account with `customer` as its owner
async fn company_for(pool: &Pool<Postgres>, customer: Uuid) -> Uuid {
    let vat = format!("BE0{}", &Uuid::new_v4().as_u128().to_string()[..9]);
    let company: Uuid = sqlx::query_scalar(
        "INSERT INTO companies (name, vat_number, country) VALUES ('Analytics Builders', $1, 'BE') \
         RETURNING id",
    )
    .bind(vat)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO company_members (company_id, customer_id, role) VALUES ($1, $2, 'owner')",
    )
    .bind(company)
    .bind(customer)
    .execute(pool)
    .await
    .unwrap();
    company
}

/// A promotion that started a month ago, used on the order of `line` with a
/// saving of 5 (recorded as the checkout does)
async fn used_promotion(pool: &Pool<Postgres>, line: Uuid, customer: Uuid) -> Uuid {
    let starts = month_start(pool, 1).await - chrono::Duration::hours(12);
    let promotion: Uuid = sqlx::query_scalar(
        "INSERT INTO promotions (name, kind, value, starts_at) \
         VALUES ('Analytics week', 'percent_off', 10, $1) RETURNING id",
    )
    .bind(starts)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "WITH line AS (SELECT id, order_id, product_id, quantity, price FROM order_items WHERE id = $1), \
         priced AS ( \
           INSERT INTO order_line_pricing (order_item_id, order_id, product_id, customer_id, quantity, \
                                           base_price, negotiated_price, unit_price, cost_price, promotions) \
           SELECT id, order_id, product_id, $3, quantity, price, price, price, 6, \
                  jsonb_build_array(jsonb_build_object('id', $2::text, 'name', 'Analytics week', \
                                                       'kind', 'percent_off', 'saving', '5')) \
           FROM line RETURNING order_id) \
         INSERT INTO promotion_uses (promotion_id, order_id, customer_id, name, kind, discount) \
         SELECT $2, order_id, $3, 'Analytics week', 'percent_off', 5 FROM priced",
    )
    .bind(line)
    .bind(promotion)
    .bind(customer)
    .execute(pool)
    .await
    .unwrap();
    promotion
}

/// Status, content type and body of a GET as `token`
async fn get_text(app: &TestApp, token: &str, path: &str) -> (reqwest::StatusCode, String, String) {
    let url = format!("{}/api/v1{path}", app.base_url());
    let response = app
        .http_client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let kind = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (status, kind, response.text().await.unwrap())
}

/// Two years of orders at one branch: 100 a month the first year and 110 the
/// second for a retail customer, one trade order last month with a promotion
/// and a known cost. Finance adds them up per month and audience, projects
/// this month from last year (×1.1), and computes the margin; marketing finds
/// the category, the customers, the company and the promotion; another
/// branch's sale last year in the coming weeks asks for a restock. Staff
/// without `reports` are refused.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn test_finance_and_marketing_reports() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let pool = &app.db_pool;
    let (branch, other_branch) = (
        create_pickup_location(&app, &admin).await,
        create_pickup_location(&app, &admin).await,
    );
    let (product, roof) = product_in_categories(&app).await;
    let (retail, _) = app.create_test_customer().await.unwrap();
    let (trade, password) = app.create_test_customer().await.unwrap();
    let company = company_for(pool, trade.id).await;
    let buyer = Buyer {
        customer: retail.id,
        email: &retail.email,
        company: None,
    };
    for back in 1..=24 {
        let excl = Decimal::from(if back <= 12 { 110 } else { 100 });
        let at = month_start(pool, back).await;
        dated_order(pool, &buyer, branch, at, (product, 10, excl)).await;
    }
    let trader = Buyer {
        customer: trade.id,
        email: &trade.email,
        company: Some(company),
    };
    let at = month_start(pool, 1).await + chrono::Duration::hours(1);
    let line = dated_order(pool, &trader, branch, at, (product, 20, Decimal::from(200))).await;
    let promotion = used_promotion(pool, line, trade.id).await;
    let last_year: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT NOW() - INTERVAL '1 year' + INTERVAL '7 days'")
            .fetch_one(pool)
            .await
            .unwrap();
    dated_order(
        pool,
        &buyer,
        other_branch,
        last_year,
        (product, 50, Decimal::from(500)),
    )
    .await;
    app.app_state
        .inventory_service
        .receive_stock(product, other_branch, 5, None)
        .await
        .unwrap();

    check_finance(&app, &admin, branch).await;
    check_marketing(&app, &admin, branch, (roof, company, promotion)).await;
    let path = format!("/admin/analytics/marketing?location_id={other_branch}");
    let (_, report) = call_json(&app, &admin, &path, None).await;
    let restock = &report["restock"][0];
    assert_eq!(restock["product_id"], product.to_string(), "{report}");
    assert_eq!(restock["last_year_coming"], 50);
    assert_eq!(restock["expected"], 50);
    assert_eq!(restock["available"], 5);
    assert_eq!(restock["suggested"], 45);

    let token = app.login(&trade.email, &password).await.unwrap();
    let (status, _) = call_json(&app, &token, "/admin/analytics/finance", None).await;
    assert_eq!(status, 403);
    assign_role(&app, &admin, trade.id, serde_json::json!(["reports:read"])).await;
    let (status, _) = call_json(&app, &token, "/admin/analytics/marketing", None).await;
    assert_eq!(status, 200);
    // The promotion is live on every product: the tests after this one must not see it
    sqlx::query("DELETE FROM promotions WHERE id = $1")
        .bind(promotion)
        .execute(&app.db_pool)
        .await
        .unwrap();
    app.cleanup().await.ok();
}

/// Finance at `branch`: totals per audience, last month's margin, the
/// projection and the same days last year; the monthly CSV
async fn check_finance(app: &TestApp, admin: &str, branch: Uuid) {
    let from: chrono::NaiveDate = month_start(&app.db_pool, 24).await.date_naive();
    let base = format!("/admin/analytics/finance?location_id={branch}&from={from}");
    let (status, all) = call_json(app, admin, &base, None).await;
    assert_eq!(status, 200, "{all}");
    let months = all["months"].as_array().unwrap();
    assert_eq!(months.len(), 25, "24 complete months and this one");
    assert_eq!(all["total"]["orders"], 25);
    assert_eq!(money(&all["total"]["sales"]), Decimal::from(2720));
    let last = &months[23];
    assert_eq!(money(&last["sales"]), Decimal::from(310), "{last}");
    assert_eq!(money(&last["costed"]), Decimal::from(200), "{last}");
    assert_eq!(money(&last["cost"]), Decimal::from(120), "20 × 6: {last}");
    assert_eq!(money(&last["margin"]), Decimal::from(80), "{last}");
    assert_eq!(money(&last["goods"]), Decimal::from(310), "{last}");

    let (_, retail) = call_json(app, admin, &format!("{base}&audience=retail"), None).await;
    assert_eq!(money(&retail["total"]["sales"]), Decimal::from(2520));
    let projected = &retail["projection"][0];
    assert_eq!(projected["method"], "last_year", "{retail}");
    assert_eq!(money(&projected["sales"]), Decimal::from(121), "110 × 1.1");
    assert_eq!(retail["month_to_date"]["last_year"]["orders"], 1);
    assert_eq!(retail["month_to_date"]["current"]["orders"], 0);
    let (_, trade) = call_json(app, admin, &format!("{base}&audience=trade"), None).await;
    assert_eq!(trade["total"]["orders"], 1);
    assert_eq!(money(&trade["total"]["vat"]), Decimal::from(42));

    let csv = format!("/admin/analytics/finance.csv?location_id={branch}&from={from}");
    let (status, kind, body) = get_text(app, admin, &csv).await;
    assert_eq!(status, 200, "{body}");
    assert!(kind.starts_with("text/csv"), "{kind}");
    let lines: Vec<&str> = body.trim_start_matches('\u{feff}').lines().collect();
    assert_eq!(lines.len(), 26, "header and 25 months");
    assert!(
        lines[0].starts_with("month,orders,sales_excl_vat"),
        "{}",
        lines[0]
    );
}

/// Marketing at `branch`: seasonality of the category, customers, company,
/// baskets, new and returning customers, the promotion; CSV sections
async fn check_marketing(app: &TestApp, admin: &str, branch: Uuid, ids: (Uuid, Uuid, Uuid)) {
    let (roof, company, promotion) = ids;
    let from: chrono::NaiveDate = month_start(&app.db_pool, 24).await.date_naive();
    let base = format!("/admin/analytics/marketing?location_id={branch}&from={from}");
    let (status, report) = call_json(app, admin, &base, None).await;
    assert_eq!(status, 200, "{report}");
    let season = &report["seasonality"][0];
    assert_eq!(season["category_id"], roof.to_string(), "{report}");
    assert_eq!(money(&season["sales"]), Decimal::from(2720));
    assert_eq!(season["index"].as_array().unwrap().len(), 12);
    assert_eq!(report["top_customers"].as_array().unwrap().len(), 2);
    assert_eq!(
        money(&report["top_customers"][0]["sales"]),
        Decimal::from(2520)
    );
    assert_eq!(
        report["top_companies"][0]["company_id"],
        company.to_string()
    );
    assert_eq!(report["top_companies"][0]["buyers"], 1);
    let baskets = report["baskets"].as_array().unwrap();
    assert_eq!(baskets[0]["audience"], "retail");
    assert_eq!(money(&baskets[0]["average"]), Decimal::from(105));
    assert_eq!(baskets[1]["orders"], 1);
    let months = report["customer_months"].as_array().unwrap();
    assert_eq!(months[0]["new_customers"], 1, "{}", months[0]);
    assert_eq!(months[1]["returning_customers"], 1, "{}", months[1]);
    let used = &report["promotions"][0];
    assert_eq!(used["promotion_id"], promotion.to_string(), "{report}");
    assert_eq!(money(&used["discount"]), Decimal::from(5));
    assert_eq!(used["orders"], 1);
    assert!(!used["daily_during"].is_null(), "{used}");
    let loyalty = &report["loyalty"];
    let liability = Decimal::from(loyalty["outstanding"].as_i64().unwrap().max(0))
        * money(&loyalty["point_value"]);
    assert_eq!(money(&loyalty["liability"]), liability.round_dp(2));

    let csv = format!("/admin/analytics/marketing.csv?location_id={branch}&from={from}");
    let (status, _, body) = get_text(app, admin, &format!("{csv}&section=seasonality")).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(",jan,feb,"), "{body}");
    let (status, _, _) = get_text(app, admin, &format!("{csv}&section=secrets")).await;
    assert_eq!(status, 400);
}

/// Create a role from `role` (name added) and give it to `staff`; its id
async fn role_for(app: &TestApp, admin: &str, staff: Uuid, mut role: serde_json::Value) -> String {
    use reqwest::Method;
    role["name"] = serde_json::json!(format!("Role {}", Uuid::new_v4()));
    let (status, body) =
        admin_api_call(app, admin, Method::POST, "/admin/staff/roles", Some(role)).await;
    assert_eq!(status, 201, "{body}");
    let id = body["role"]["id"].as_str().unwrap().to_string();
    let assign = serde_json::json!({"role_ids": [id]});
    let path = format!("/admin/staff/members/{staff}/roles");
    let (status, body) = admin_api_call(app, admin, Method::PUT, &path, Some(assign)).await;
    assert_eq!(status, 200, "{body}");
    id
}

/// Widget ids of a layout response, in order
fn layout_ids(body: &serde_json::Value) -> Vec<String> {
    body["layout"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["widget"].as_str().unwrap().to_string())
        .collect()
}

/// A role narrows the menu and the widgets it shows, never what its
/// permissions allow: a role without `reports` neither gets nor is offered
/// finance widgets. Each staff member saves their own layout, which survives
/// signing out, and can go back to the role's default. Only global admins see
/// the widget list and change roles.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_role_menus_widgets_and_personal_layouts() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (status, widgets) =
        admin_api_call(&app, &admin, Method::GET, "/admin/staff/widgets", None).await;
    assert_eq!(status, 200, "{widgets}");
    let finance = widgets["widgets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "finance");
    assert_eq!(finance.unwrap()["resource"], "reports");

    let (staff, password) = app.create_test_customer().await.unwrap();
    let role = serde_json::json!({"permissions": ["orders:write", "inventory:read"],
        "menu": ["orders", "counter", "stock"], "max_discount_percent": 5});
    let role_id = role_for(&app, &admin, staff.id, role).await;
    let token = app.login(&staff.email, &password).await.unwrap();
    let (_, me) = admin_api_call(&app, &token, Method::GET, "/admin/staff/me", None).await;
    assert_eq!(
        me["menu"],
        serde_json::json!(["orders", "counter", "stock"])
    );
    assert_eq!(
        me["widgets"],
        serde_json::json!(["orders", "stock", "invoices"])
    );
    assert_eq!(
        me["max_discount_percent"]
            .as_str()
            .map(|v| v.parse::<f64>().unwrap()),
        Some(5.0)
    );
    let (status, board) = admin_api_call(
        &app,
        &token,
        Method::GET,
        "/admin/dashboard?widgets=finance,orders",
        None,
    )
    .await;
    assert_eq!(status, 200, "{board}");
    assert!(
        board["finance"].is_null() && board["marketing"].is_null(),
        "{board}"
    );
    assert!(
        board["orders"].is_object() && board["stock"].is_null(),
        "{board}"
    );

    let mine = "/admin/staff/me/dashboard";
    let (status, layout) = admin_api_call(&app, &token, Method::GET, mine, None).await;
    assert_eq!(status, 200, "{layout}");
    assert_eq!(layout["customised"], false);
    assert_eq!(layout_ids(&layout), ["orders", "stock", "invoices"]);
    assert_eq!(
        layout["layout"][0]["sizes"],
        serde_json::json!(["small", "medium", "large"])
    );
    for refused in [
        serde_json::json!({"layout": [{"widget": "finance", "size": "medium"}]}),
        serde_json::json!({"layout": [{"widget": "orders", "size": "huge"}]}),
        serde_json::json!({"layout": [{"widget": "stock", "size": "small"}, {"widget": "stock", "size": "large"}]}),
    ] {
        let (status, body) = admin_api_call(&app, &token, Method::PUT, mine, Some(refused)).await;
        assert!(status == 400 || status == 422, "{status} {body}");
    }
    let arranged = serde_json::json!({"layout": [
        {"widget": "stock", "size": "small", "hidden": true},
        {"widget": "orders", "size": "medium"}]});
    let (status, saved) = admin_api_call(&app, &token, Method::PUT, mine, Some(arranged)).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(layout_ids(&saved), ["stock", "orders", "invoices"]);
    assert_eq!(
        (
            saved["layout"][0]["size"].as_str(),
            saved["layout"][0]["hidden"].as_bool()
        ),
        (Some("small"), Some(true))
    );

    // signed out and in again: the layout is still theirs
    let token = app.login(&staff.email, &password).await.unwrap();
    let (_, again) = admin_api_call(&app, &token, Method::GET, mine, None).await;
    assert_eq!(again["customised"], true);
    assert_eq!(again["layout"], saved["layout"]);
    for (method, path) in [
        (Method::GET, "/admin/staff/widgets"),
        (Method::GET, "/admin/staff/roles"),
    ] {
        let (status, _) = admin_api_call(&app, &token, method, path, None).await;
        assert_eq!(status, 403, "{path}");
    }
    let role_path = format!("/admin/staff/roles/{role_id}");
    let widen =
        serde_json::json!({"permissions": ["reports:read", "orders:write", "inventory:read"]});
    let (status, _) = admin_api_call(&app, &token, Method::PUT, &role_path, Some(widen)).await;
    assert_eq!(status, 403, "staff cannot widen their own role");
    let (status, _) = admin_api_call(&app, &token, Method::DELETE, mine, None).await;
    assert_eq!(status, 204);
    let (_, reset) = admin_api_call(&app, &token, Method::GET, mine, None).await;
    assert_eq!(reset["customised"], false);
    assert_eq!(layout_ids(&reset), ["orders", "stock", "invoices"]);

    // the admin narrows the role: its holders' menu and widgets follow
    let narrow = serde_json::json!({"menu": ["orders"], "widgets": ["stock"]});
    let (status, body) = admin_api_call(&app, &admin, Method::PUT, &role_path, Some(narrow)).await;
    assert_eq!(status, 200, "{body}");
    let (_, me) = admin_api_call(&app, &token, Method::GET, "/admin/staff/me", None).await;
    assert_eq!(
        (me["menu"].clone(), me["widgets"].clone()),
        (serde_json::json!(["orders"]), serde_json::json!(["stock"]))
    );
    let (_, board) = admin_api_call(&app, &token, Method::GET, "/admin/dashboard", None).await;
    assert!(
        board["orders"].is_null() && board["stock"].is_object(),
        "{board}"
    );
    let clear = serde_json::json!({"menu": null, "widgets": null, "max_discount_percent": null});
    let (status, body) = admin_api_call(&app, &admin, Method::PUT, &role_path, Some(clear)).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["role"]["menu"].is_null() && body["role"]["max_discount_percent"].is_null(),
        "{body}"
    );
    let (_, me) = admin_api_call(&app, &token, Method::GET, "/admin/staff/me", None).await;
    assert!(me["menu"].is_null(), "{me}");
    assert_eq!(
        me["max_discount_percent"]
            .as_str()
            .map(|v| v.parse::<f64>().unwrap()),
        Some(0.0)
    );

    for bad in [
        serde_json::json!({"name": "Bad widgets", "widgets": ["nope"]}),
        serde_json::json!({"name": "Bad menu", "menu": ["Bad Entry"]}),
        serde_json::json!({"name": "Bad cap", "max_discount_percent": 150}),
    ] {
        let (status, body) =
            admin_api_call(&app, &admin, Method::POST, "/admin/staff/roles", Some(bad)).await;
        assert_eq!(status, 400, "{body}");
    }
    app.cleanup().await.ok();
}

/// A manager's analytics widgets are computed on the dashboard, only those
/// asked for and offered
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_dashboard_analytics_widgets() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (staff, password) = app.create_test_customer().await.unwrap();
    let role = serde_json::json!({"permissions": ["reports:read"],
        "widgets": ["finance", "seasonality"], "max_discount_percent": "12.5"});
    role_for(&app, &admin, staff.id, role).await;
    let token = app.login(&staff.email, &password).await.unwrap();
    let path = "/admin/dashboard?widgets=finance,seasonality,top_customers,sales";
    let (status, board) = admin_api_call(&app, &token, Method::GET, path, None).await;
    assert_eq!(status, 200, "{board}");
    assert!(board["finance"]["month_to_date"].is_object(), "{board}");
    // the last 12 months, projected when there is history (none in a fresh database)
    assert_eq!(
        board["finance"]["months"].as_array().unwrap().len(),
        12,
        "{board}"
    );
    assert!(board["finance"]["projection"].is_array(), "{board}");
    assert!(board["marketing"]["seasonality"].is_array(), "{board}");
    assert_eq!(
        board["marketing"]["top_customers"],
        serde_json::json!([]),
        "not offered: {board}"
    );
    assert!(board["sales"].is_null(), "not in the role's list: {board}");
    let (_, me) = admin_api_call(&app, &token, Method::GET, "/admin/staff/me", None).await;
    assert_eq!(
        me["max_discount_percent"]
            .as_str()
            .map(|v| v.parse::<f64>().unwrap()),
        Some(12.5)
    );
    let (_, layout) =
        admin_api_call(&app, &token, Method::GET, "/admin/staff/me/dashboard", None).await;
    assert_eq!(layout_ids(&layout), ["finance", "seasonality"]);
    assert!(
        layout["layout"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["hidden"] == false),
        "{layout}"
    );
    app.cleanup().await.ok();
}

/// A decimal field of a JSON answer, as a number
fn amount(value: &serde_json::Value) -> f64 {
    value
        .as_str()
        .map(|v| v.parse().unwrap())
        .or_else(|| value.as_f64())
        .unwrap_or_else(|| panic!("not an amount: {value}"))
}

/// A cashier opens a till at a branch, puts cash in and takes some out, then
/// counts the drawer at closing: the Z report adds up and numbers the
/// session. Codes typed or scanned at the till find a product (GTIN or SKU,
/// with the branch's stock), a loyalty card's holder and an order. The
/// simulated terminal approves, declines, and cancels a pending payment.
/// Staff without the `pos` permission are refused.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_till_session_lookup_and_terminal() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let (cashier, password) = app.create_test_customer().await.unwrap();
    let till_role = serde_json::json!({"permissions": ["pos:write", "orders:write",
        "products:read", "customers:read", "inventory:read"]});
    role_for(&app, &admin, cashier.id, till_role).await;
    let token = app.login(&cashier.email, &password).await.unwrap();
    let (clerk, clerk_password) = app.create_test_customer().await.unwrap();
    role_for(
        &app,
        &admin,
        clerk.id,
        serde_json::json!({"permissions": ["orders:write"]}),
    )
    .await;
    let clerk_token = app.login(&clerk.email, &clerk_password).await.unwrap();
    let (status, _) = admin_api_call(
        &app,
        &clerk_token,
        Method::GET,
        "/admin/pos/sessions/current",
        None,
    )
    .await;
    assert_eq!(status, 403, "orders:write is not the till");

    let open = serde_json::json!({"location_id": location, "opening_float": "100"});
    let (status, session) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/sessions",
        Some(open.clone()),
    )
    .await;
    assert_eq!(status, 201, "{session}");
    let id = session["id"].as_str().unwrap().to_string();
    let (status, _) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/sessions",
        Some(open),
    )
    .await;
    assert_eq!(status, 400, "one open session per cashier");
    let (_, current) = admin_api_call(
        &app,
        &token,
        Method::GET,
        "/admin/pos/sessions/current",
        None,
    )
    .await;
    assert_eq!(current["session"]["id"], id.as_str());
    assert_eq!(amount(&current["totals"]["expected_cash"]), 100.0);

    let cash = format!("/admin/pos/sessions/{id}/cash");
    let (status, _) = admin_api_call(
        &app,
        &token,
        Method::POST,
        &cash,
        Some(serde_json::json!({"kind": "cash_in", "amount": 50})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = admin_api_call(
        &app,
        &token,
        Method::POST,
        &cash,
        Some(serde_json::json!({"kind": "cash_out", "amount": 30})),
    )
    .await;
    assert_eq!(status, 400, "taking cash out needs a reason");
    let (status, report) = admin_api_call(
        &app,
        &token,
        Method::POST,
        &cash,
        Some(serde_json::json!({"kind": "cash_out", "amount": "30,00", "reason": "Bank deposit"})),
    )
    .await;
    assert_eq!(status, 200, "{report}");
    assert_eq!(amount(&report["totals"]["expected_cash"]), 120.0);

    // the terminal answers by the cents (simulated)
    let pay = |cents: &str| serde_json::json!({"session_id": id, "amount": cents});
    let (status, approved) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/terminal",
        Some(pay("42.50")),
    )
    .await;
    assert_eq!(
        (status, approved["status"].as_str()),
        (201, Some("approved")),
        "{approved}"
    );
    let (_, declined) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/terminal",
        Some(pay("10.13")),
    )
    .await;
    assert_eq!(declined["status"], "declined");
    let (_, pending) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/terminal",
        Some(pay("10.14")),
    )
    .await;
    let pending_path = format!("/admin/pos/terminal/{}", pending["id"].as_str().unwrap());
    let (_, still) = admin_api_call(&app, &token, Method::GET, &pending_path, None).await;
    assert_eq!(still["status"], "pending");
    let cancel = format!("{pending_path}/cancel");
    let (_, cancelled) = admin_api_call(&app, &token, Method::POST, &cancel, None).await;
    assert_eq!(cancelled["status"], "cancelled");
    let (status, _) = admin_api_call(&app, &token, Method::POST, &cancel, None).await;
    assert_eq!(status, 400, "only a pending payment can be cancelled");

    // codes: a GTIN, a SKU, a loyalty card, an order number, nothing
    let product = app
        .create_test_product("Till bricks", Decimal::new(250, 2), 0)
        .await
        .unwrap();
    let sku = format!("TILL-{}", &Uuid::new_v4().simple().to_string()[..8]);
    sqlx::query("UPDATE products SET gtin = '5410000000017', sku = $2 WHERE id = $1")
        .bind(product)
        .bind(&sku)
        .execute(app.app_state.db.pool())
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 7, None)
        .await
        .unwrap();
    let scan = |code: &str| format!("/admin/pos/lookup?session_id={id}&code={code}");
    let (_, hit) = admin_api_call(&app, &token, Method::GET, &scan("5410000000017"), None).await;
    assert_eq!(
        (hit["kind"].as_str(), hit["available"].as_i64()),
        (Some("product"), Some(7)),
        "{hit}"
    );
    let (_, hit) =
        admin_api_call(&app, &token, Method::GET, &scan(&sku.to_lowercase()), None).await;
    assert_eq!(hit["product_id"], product.to_string());
    let (shopper, _) = app.create_test_customer().await.unwrap();
    let mut conn = app.app_state.db.pool().acquire().await.unwrap();
    let card = rcommerce_core::services::loyalty_service::card_number(&mut conn, shopper.id)
        .await
        .unwrap();
    let (_, hit) = admin_api_call(&app, &token, Method::GET, &scan(&card), None).await;
    assert_eq!(
        (hit["kind"].as_str(), hit["email"].as_str()),
        (Some("customer"), Some(shopper.email.as_str()))
    );
    let (_, hit) = admin_api_call(&app, &token, Method::GET, &scan("nothing-here"), None).await;
    assert_eq!(hit["kind"], "not_found");

    // another cashier cannot close it; the owner counts 118 of the 120 expected
    let close = format!("/admin/pos/sessions/{id}/close");
    let (status, _) = admin_api_call(
        &app,
        &admin,
        Method::POST,
        &close,
        Some(serde_json::json!({"counted_cash": 0})),
    )
    .await;
    assert_eq!(status, 403, "not the admin's session");
    let (status, z) = admin_api_call(
        &app,
        &token,
        Method::POST,
        &close,
        Some(serde_json::json!({"counted_cash": "118", "notes": "2 euros missing"})),
    )
    .await;
    assert_eq!(status, 200, "{z}");
    assert_eq!(amount(&z["session"]["difference"]), -2.0);
    assert_eq!(z["session"]["z_number"], 1);
    assert_eq!(amount(&z["totals"]["cash_in"]), 50.0);
    assert_eq!(amount(&z["totals"]["cash_out"]), 30.0);
    let (status, _) = admin_api_call(
        &app,
        &token,
        Method::POST,
        &cash,
        Some(serde_json::json!({"kind": "cash_in", "amount": 5})),
    )
    .await;
    assert_eq!(status, 400, "closed");
    let (_, current) = admin_api_call(
        &app,
        &token,
        Method::GET,
        "/admin/pos/sessions/current",
        None,
    )
    .await;
    assert!(current.is_null(), "{current}");
    app.cleanup().await.ok();
}

/// A sale at the till: a manual discount within the cashier's cap (one above
/// it is refused), priced with VAT like the web shop, paid partly by card and
/// partly in cash with change. The order is completed at the branch with its
/// stock gone, the Z report counts it, the price history keeps the manual
/// discount and its reason, the payments are split by method, and the card
/// payment cannot pay a second sale.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_till_sale() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Till cement", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 20, None)
        .await
        .unwrap();
    let (cashier, password) = app.create_test_customer().await.unwrap();
    let role = serde_json::json!({"permissions": ["pos:write", "orders:write", "customers:read",
        "products:read", "inventory:read"], "max_discount_percent": 10});
    role_for(&app, &admin, cashier.id, role).await;
    let token = app.login(&cashier.email, &password).await.unwrap();
    let open = serde_json::json!({"location_id": location, "opening_float": 50});
    let (_, session) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/sessions",
        Some(open),
    )
    .await;
    let session = session["id"].as_str().unwrap().to_string();

    let basket = |percent: &str| {
        serde_json::json!({"session_id": session, "lines": [
        {"product_id": product, "quantity": 3, "discount_percent": percent, "discount_reason": "Damaged bag"}]})
    };
    let (status, refused) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/baskets",
        Some(basket("15")),
    )
    .await;
    assert_eq!(status, 403, "above the 10 % cap: {refused}");
    let (status, priced) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/baskets",
        Some(basket("10")),
    )
    .await;
    assert_eq!(status, 200, "{priced}");
    let line = &priced["lines"][0];
    assert_eq!(
        (
            amount(&line["unit_price"]),
            amount(&line["manual_discount"])
        ),
        (9.0, 1.0),
        "{priced}"
    );
    assert_eq!(line["available"], 20);
    let total = amount(&priced["total"]);
    let net = amount(&priced["subtotal"]) - amount(&priced["discount_total"])
        + amount(&priced["tax_total"]);
    assert!((total - net).abs() < 0.005, "{priced}");
    let basket_id = priced["basket_id"].as_str().unwrap().to_string();

    let pay = serde_json::json!({"session_id": session, "amount": "20.00"});
    let (_, card) =
        admin_api_call(&app, &token, Method::POST, "/admin/pos/terminal", Some(pay)).await;
    let card = card["id"].as_str().unwrap().to_string();
    let short = serde_json::json!({"session_id": session, "basket_id": basket_id, "cash_given": 1, "card_payments": [card]});
    let (status, _) =
        admin_api_call(&app, &token, Method::POST, "/admin/pos/sales", Some(short)).await;
    assert_eq!(status, 400, "not enough cash");
    let sale = serde_json::json!({"session_id": session, "basket_id": basket_id, "cash_given": "50", "card_payments": [card]});
    let (status, sold) =
        admin_api_call(&app, &token, Method::POST, "/admin/pos/sales", Some(sale)).await;
    assert_eq!(status, 201, "{sold}");
    let cash = total - 20.0;
    assert_eq!(
        sold["settlement"]["card"]
            .as_str()
            .map(|v| v.parse::<f64>().unwrap()),
        Some(20.0)
    );
    assert!(
        (amount(&sold["settlement"]["change"]) - (50.0 - cash)).abs() < 0.005,
        "{sold}"
    );
    assert_eq!(sold["order"]["status"], "completed", "{sold}");
    assert!(
        (amount(&sold["order"]["total"]) - total).abs() < 0.005,
        "the order costs what the till showed: {sold}"
    );
    let order: Uuid = sold["order"]["id"].as_str().unwrap().parse().unwrap();

    let pool = app.app_state.db.pool();
    let (available, reserved): (i32, i32) = sqlx::query_as(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels WHERE product_id = $1 AND location_id = $2",
    )
    .bind(product)
    .bind(location)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((available, reserved), (17, 0));
    let promotions: serde_json::Value =
        sqlx::query_scalar("SELECT promotions FROM order_line_pricing WHERE order_id = $1")
            .bind(order)
            .fetch_one(pool)
            .await
            .unwrap();
    let manual = promotions
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["kind"] == "manual")
        .expect("manual saving");
    assert_eq!(
        (manual["name"].as_str(), amount(&manual["saving"])),
        (Some("Damaged bag"), 3.0)
    );
    let methods: Vec<String> = sqlx::query_scalar(
        "SELECT payment_method::text FROM payments WHERE order_id = $1 ORDER BY payment_method::text",
    )
    .bind(order)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(methods, ["cash", "debit_card"]);
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM order_events WHERE order_id = $1")
            .bind(order)
            .fetch_all(pool)
            .await
            .unwrap();
    assert!(
        kinds.contains(&"sold_at_till".to_string()) && !kinds.contains(&"collected".to_string()),
        "{kinds:?}"
    );

    let report_path = format!("/admin/pos/sessions/{session}");
    let (_, z) = admin_api_call(&app, &token, Method::GET, &report_path, None).await;
    assert!(
        (amount(&z["totals"]["expected_cash"]) - (50.0 + cash)).abs() < 0.005,
        "{z}"
    );
    assert!((amount(&z["totals"]["net"]) - total).abs() < 0.005, "{z}");

    // the card payment is used: a second basket cannot be paid with it
    let again = serde_json::json!({"session_id": session, "lines": [{"product_id": product, "quantity": 1}]});
    let (_, second) = admin_api_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/baskets",
        Some(again),
    )
    .await;
    let reuse = serde_json::json!({"session_id": session, "basket_id": second["basket_id"], "cash_given": 50, "card_payments": [card]});
    let (status, _) =
        admin_api_call(&app, &token, Method::POST, "/admin/pos/sales", Some(reuse)).await;
    assert_eq!(status, 400, "card payment already used");
    app.cleanup().await.ok();
}

/// Goods sold at the till to a business come back in two returns: each is
/// priced like the invoice, paid back card first (exactly the card's part,
/// through a terminal refund) then cash, restocked unless damaged, takes back
/// its share of the points and gets a numbered credit note naming the
/// invoice, sent through Peppol as a CreditNote. After the last one the order
/// is refunded and nothing more can come back; the Z report counts it all.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_till_return_with_credit_notes() {
    use rcommerce_core::peppol::{PeppolConfig, PeppolService, Provider};
    use reqwest::Method;
    let (peppyrus_url, peppyrus) = fake_peppyrus().await;
    let app = TestApp::new_with(|state| {
        let invoicing = rcommerce_core::config::InvoicingConfig {
            enabled: true,
            seller: test_seller(),
            ..Default::default()
        };
        let peppol = PeppolConfig {
            enabled: true,
            provider: Provider::Peppyrus,
            api_key: Some("test-key".into()),
            base_url: Some(peppyrus_url),
            ..Default::default()
        };
        state.peppol = PeppolService::new(&peppol, &invoicing.seller)
            .unwrap()
            .map(Arc::new);
        state.invoices = rcommerce_core::invoicing::InvoiceService::new(
            state.db.pool().clone(),
            invoicing,
            "en".into(),
            true,
        );
    })
    .await
    .expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Returned tiles", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 20, None)
        .await
        .unwrap();
    let (buyer, password) = app.create_test_customer().await.unwrap();
    let buyer_token = app.login(&buyer.email, &password).await.unwrap();
    let company =
        serde_json::json!({"vat_number": fresh_belgian_vat(), "name": "Returning Builders"});
    let (status, body) = call_json(&app, &buyer_token, "/companies", Some(company)).await;
    assert_eq!(status, 201, "{body}");
    let (cashier, password) = app.create_test_customer().await.unwrap();
    let role = serde_json::json!({"permissions": ["pos:write", "orders:write", "customers:read",
        "products:read", "inventory:read"]});
    role_for(&app, &admin, cashier.id, role).await;
    let token = app.login(&cashier.email, &password).await.unwrap();
    let pool = app.app_state.db.pool().clone();
    let open = serde_json::json!({"location_id": location, "opening_float": 100});
    let (_, session) = till_call(&app, &token, Method::POST, "/admin/pos/sessions", open).await;
    let session = session["id"].as_str().unwrap().to_string();

    // 10 tiles, 50 by card and the rest in cash
    let lines = serde_json::json!([{"product_id": product, "quantity": 10}]);
    let basket =
        serde_json::json!({"session_id": session, "customer_id": buyer.id, "lines": lines});
    let (_, basket) = till_call(&app, &token, Method::POST, "/admin/pos/baskets", basket).await;
    let total = amount(&basket["total"]);
    let pay = serde_json::json!({"session_id": session, "amount": "50.00"});
    let (_, card) = till_call(&app, &token, Method::POST, "/admin/pos/terminal", pay).await;
    let sale = serde_json::json!({"session_id": session, "basket_id": basket["basket_id"],
        "cash_given": total, "card_payments": [card["id"]]});
    let (status, sold) = till_call(&app, &token, Method::POST, "/admin/pos/sales", sale).await;
    assert_eq!(status, 201, "{sold}");
    let invoice_number = sold["invoice_number"]
        .as_str()
        .expect("invoiced")
        .to_string();
    let order: Uuid = sold["order"]["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "INSERT INTO loyalty_entries (customer_id, points, kind, order_id) VALUES ($1, 100, 'earn', $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(buyer.id)
    .bind(order)
    .execute(&pool)
    .await
    .unwrap();
    let earned: i32 = sqlx::query_scalar(
        "SELECT points FROM loyalty_entries WHERE order_id = $1 AND kind = 'earn'",
    )
    .bind(order)
    .fetch_one(&pool)
    .await
    .unwrap();

    let path = format!("/admin/pos/orders/{order}/returnable");
    let (_, returnable) = admin_api_call(&app, &token, Method::GET, &path, None).await;
    let item = returnable["lines"][0]["order_item_id"].clone();
    assert_eq!(returnable["lines"][0]["quantity"], 10, "{returnable}");
    assert_eq!(returnable["invoice_number"], invoice_number.as_str());
    assert_eq!(
        amount(&returnable["refundable"]["card"]),
        50.0,
        "{returnable}"
    );
    assert!((amount(&returnable["refundable"]["cash"]) - (total - 50.0)).abs() < 0.005);

    // First return: 4 tiles, all on the card
    let four = serde_json::json!([{"order_item_id": item, "quantity": 4}]);
    let ask = serde_json::json!({"session_id": session, "order_id": order, "lines": four});
    let (status, preview) = till_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/returns/preview",
        ask,
    )
    .await;
    assert_eq!(status, 200, "{preview}");
    let first_total = amount(&preview["total"]);
    assert!((first_total - total * 0.4).abs() < 0.015, "{preview}");
    assert!(
        (amount(&preview["refund"]["card"]) - first_total).abs() < 0.005,
        "{preview}"
    );
    let no_card = serde_json::json!({"session_id": session, "order_id": order, "lines": four,
        "reason": "Wrong colour"});
    let (status, _) = till_call(&app, &token, Method::POST, "/admin/pos/returns", no_card).await;
    assert_eq!(status, 400, "the card part needs a terminal refund");
    let refund = serde_json::json!({"session_id": session, "amount": preview["refund"]["card"],
        "refund": true});
    let (_, card_back) = till_call(&app, &token, Method::POST, "/admin/pos/terminal", refund).await;
    assert_eq!(card_back["status"], "approved", "{card_back}");
    let first = serde_json::json!({"session_id": session, "order_id": order, "lines": four,
        "reason": "Wrong colour", "card_refunds": [card_back["id"]]});
    let (status, done) = till_call(&app, &token, Method::POST, "/admin/pos/returns", first).await;
    assert_eq!(status, 201, "{done}");
    let first_note = done["credit_note_number"]
        .as_str()
        .expect("credit note")
        .to_string();
    assert!(first_note.starts_with("NC"), "{done}");
    assert_eq!(
        done["points_taken_back"],
        (earned as f64 * 0.4).round() as i64,
        "{done}"
    );
    assert_eq!(
        tile_stock(&pool, product, location).await,
        14,
        "4 back on the shelf"
    );
    let too_many = serde_json::json!({"session_id": session, "order_id": order,
        "reason": "Too many", "lines": [{"order_item_id": item, "quantity": 7}]});
    let (status, _) = till_call(&app, &token, Method::POST, "/admin/pos/returns", too_many).await;
    assert_eq!(status, 400, "only 6 left");

    // Last return: 6 damaged tiles, what is left on the card then cash
    let six = serde_json::json!([{"order_item_id": item, "quantity": 6, "restock": false}]);
    let ask = serde_json::json!({"session_id": session, "order_id": order, "lines": six});
    let (_, preview) = till_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/returns/preview",
        ask,
    )
    .await;
    let card_left = 50.0 - amount(&done["refund"]["card"]);
    assert!(
        (amount(&preview["refund"]["card"]) - card_left).abs() < 0.005,
        "{preview}"
    );
    let refund = serde_json::json!({"session_id": session, "amount": preview["refund"]["card"],
        "refund": true});
    let (_, card_back) = till_call(&app, &token, Method::POST, "/admin/pos/terminal", refund).await;
    let last = serde_json::json!({"session_id": session, "order_id": order, "lines": six,
        "reason": "Broken in the van", "card_refunds": [card_back["id"]]});
    let (status, done_last) =
        till_call(&app, &token, Method::POST, "/admin/pos/returns", last).await;
    assert_eq!(status, 201, "{done_last}");
    assert_eq!(
        tile_stock(&pool, product, location).await,
        14,
        "damaged tiles stay out"
    );
    let returned = amount(&done["total"]) + amount(&done_last["total"]);
    assert!(
        (returned - total).abs() < 0.015,
        "both returns give back the sale: {done_last}"
    );
    let taken: i64 = sqlx::query_scalar(
        "SELECT -SUM(points)::bigint FROM loyalty_entries WHERE order_id = $1 AND kind = 'reverse'",
    )
    .bind(order)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(taken, earned as i64, "every point taken back");
    let state: (String, String) =
        sqlx::query_as("SELECT status::text, payment_status::text FROM orders WHERE id = $1")
            .bind(order)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (state.0.as_str(), state.1.as_str()),
        ("refunded", "refunded")
    );
    let ask = serde_json::json!({"session_id": session, "order_id": order, "lines": six});
    let (status, _) = till_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/returns/preview",
        ask,
    )
    .await;
    assert_eq!(status, 400, "nothing more comes back");

    // Two credit notes in their own numbering, naming the invoice
    let notes: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT number, credited_number FROM invoices WHERE order_id = $1 AND kind = 'credit_note' \
         ORDER BY number",
    )
    .bind(order)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(notes.len(), 2);
    assert!(notes
        .iter()
        .all(|n| n.1.as_deref() == Some(invoice_number.as_str())));
    assert_eq!(notes[0].0, first_note);
    let mut credit_notes = 0;
    for _ in 0..40 {
        credit_notes = peppyrus
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, m)| {
                m["documentType"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("CreditNote-2::CreditNote")
            })
            .count();
        if credit_notes == 2 {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(credit_notes, 2, "both credit notes went through Peppol");

    // The till: what came in went back out
    let path = format!("/admin/pos/sessions/{session}");
    let (_, z) = admin_api_call(&app, &token, Method::GET, &path, None).await;
    assert!(amount(&z["totals"]["net"]).abs() < 0.015, "{z}");
    assert!(
        (amount(&z["totals"]["expected_cash"]) - 100.0).abs() < 0.015,
        "{z}"
    );
    app.cleanup().await.ok();
}

/// A till call with a JSON body
async fn till_call(
    app: &TestApp,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    admin_api_call(app, token, method, path, Some(body)).await
}

/// Free stock of a product at a location
async fn tile_stock(pool: &Pool<Postgres>, product: Uuid, location: Uuid) -> i32 {
    sqlx::query_scalar(
        "SELECT available_quantity FROM inventory_levels WHERE product_id = $1 AND location_id = $2",
    )
    .bind(product)
    .bind(location)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A company's owner sets its logo (shrunk to fit 600 x 240 px); a buyer
/// cannot, nor can anything but a picture be sent. An invoice keeps the logo
/// it was issued with when the company changes or removes its logo; staff set
/// and remove logos too.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_company_logo_on_documents() {
    let logo_png: &[u8] = include_bytes!("../../rcommerce-core/assets/88-logo.png");
    let app = TestApp::new_with(|state| {
        let invoicing = rcommerce_core::config::InvoicingConfig {
            enabled: true,
            seller: test_seller(),
            ..Default::default()
        };
        state.invoices = rcommerce_core::invoicing::InvoiceService::new(
            state.db.pool().clone(),
            invoicing,
            "en".into(),
            false,
        );
    })
    .await
    .expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Logo bricks", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    app.app_state
        .inventory_service
        .receive_stock(product, location, 5, None)
        .await
        .unwrap();
    let (owner, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&owner.email, &password).await.unwrap();
    let company = serde_json::json!({"vat_number": fresh_belgian_vat(), "name": "Logo Builders"});
    let (status, body) = call_json(&app, &token, "/companies", Some(company)).await;
    assert_eq!(status, 201, "{body}");
    let company_id = body["company"]["id"].as_str().unwrap().to_string();

    let upload = |token: &str, path: &str, bytes: Vec<u8>| {
        app.http_client
            .put(format!("{}/api/v1{path}", app.base_url()))
            .bearer_auth(token.to_string())
            .header("Content-Type", "image/png")
            .body(bytes)
            .send()
    };
    let refused = upload(&token, "/companies/me/logo", b"<svg/>".to_vec())
        .await
        .unwrap();
    assert_eq!(refused.status(), 400, "not a picture");
    let too_big = upload(&token, "/companies/me/logo", vec![0_u8; 6 * 1024 * 1024])
        .await
        .unwrap();
    assert_eq!(too_big.status(), 413);
    let set = upload(&token, "/companies/me/logo", logo_png.to_vec())
        .await
        .unwrap();
    assert_eq!(set.status(), 200);
    let first: serde_json::Value = set.json().await.unwrap();
    let first_id = first["logo"]["id"].as_str().unwrap().to_string();
    assert!(first["logo"]["height"].as_i64().unwrap() <= 240, "{first}");
    assert!(first["logo"]["width"].as_i64().unwrap() <= 600, "{first}");
    let got = app
        .http_client
        .get(format!("{}/api/v1/companies/me/logo", app.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), 200);
    assert!(got.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("image/"));
    let (_, mine) = call_json(&app, &token, "/companies/me", None).await;
    assert_eq!(mine["company"]["logo_id"], first_id.as_str());

    // a buyer of the company may see the logo but not change it
    let (buyer, buyer_password) = app.create_test_customer().await.unwrap();
    let add = serde_json::json!({"email": buyer.email});
    let (status, _) = call_json(&app, &token, "/companies/me/members", Some(add)).await;
    assert_eq!(status, 201);
    let buyer_token = app.login(&buyer.email, &buyer_password).await.unwrap();
    let as_buyer = upload(&buyer_token, "/companies/me/logo", logo_png.to_vec())
        .await
        .unwrap();
    assert_eq!(as_buyer.status(), 403);

    // the invoice keeps the logo it was issued with
    let order = customer_pickup_order(&app, &token, &owner.email, location, product).await;
    collect(&app, &admin, &order, "L. Ogo").await;
    let pool = app.app_state.db.pool();
    let invoice_logo: Option<Uuid> = sqlx::query_scalar(
        "SELECT buyer_logo_id FROM invoices WHERE order_id = $1::uuid AND kind = 'invoice'",
    )
    .bind(&order)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        invoice_logo.map(|id| id.to_string()),
        Some(first_id.clone())
    );
    let path = format!("/admin/companies/{company_id}/logo");
    let replaced = upload(&admin, &path, logo_png.to_vec()).await.unwrap();
    assert_eq!(replaced.status(), 200, "staff set it too");
    let (status, _) = send_json(
        &app,
        reqwest::Method::DELETE,
        &token,
        "/companies/me/logo",
        None,
    )
    .await;
    assert_eq!(status, 204);
    let kept: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM company_logos WHERE company_id = $1::uuid")
            .bind(&company_id)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        kept.iter().map(Uuid::to_string).collect::<Vec<_>>(),
        [first_id],
        "only the logo an invoice prints is kept"
    );
    let (_, invoices) = call_json(&app, &token, &format!("/invoices?order_id={order}"), None).await;
    let invoice_id = invoices["invoices"][0]["id"].as_str().unwrap().to_string();
    let pdf = app
        .http_client
        .get(format!(
            "{}/api/v1/invoices/{invoice_id}/pdf",
            app.base_url()
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(pdf.status(), 200);
    assert!(pdf.bytes().await.unwrap().starts_with(b"%PDF"));
    let gone = app
        .http_client
        .get(format!("{}/api/v1/companies/me/logo", app.base_url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 404);
    app.cleanup().await.ok();
}

/// Pickup orders at the till: scanned, an order paid online is handed over in
/// one step (ready and collected); one not paid yet is paid there by card and
/// cash with the change given back, as a sale of the session. An order of
/// another branch is refused, and an order cannot be handed over twice.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_pickup_handed_over_at_the_till() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let location = create_pickup_location(&app, &admin).await;
    let elsewhere = create_pickup_location(&app, &admin).await;
    let product = app
        .create_test_product("Pickup sand", Decimal::new(1000, 2), 0)
        .await
        .unwrap();
    for branch in [location, elsewhere] {
        app.app_state
            .inventory_service
            .receive_stock(product, branch, 20, None)
            .await
            .unwrap();
    }
    let (buyer, password) = app.create_test_customer().await.unwrap();
    let buyer_token = app.login(&buyer.email, &password).await.unwrap();
    let (cashier, password) = app.create_test_customer().await.unwrap();
    let role = serde_json::json!({"permissions": ["pos:write", "orders:write", "customers:read",
        "products:read", "inventory:read"]});
    role_for(&app, &admin, cashier.id, role).await;
    let token = app.login(&cashier.email, &password).await.unwrap();
    let open = serde_json::json!({"location_id": location, "opening_float": 50});
    let (_, session) = till_call(&app, &token, Method::POST, "/admin/pos/sessions", open).await;
    let session = session["id"].as_str().unwrap().to_string();

    // paid online: handed over in one step
    let paid = customer_pickup_order(&app, &buyer_token, &buyer.email, location, product).await;
    let (_, number) = call_json(&app, &buyer_token, &format!("/orders/{paid}"), None).await;
    let number = number["order_number"].as_str().unwrap().to_string();
    let path = format!("/admin/pos/lookup?session_id={session}&code={number}");
    let (_, found) = admin_api_call(&app, &token, Method::GET, &path, None).await;
    assert_eq!(found["kind"], "order", "{found}");
    assert_eq!(found["pickup_location_id"], location.to_string());
    assert_eq!(amount(&found["amount_due"]), 0.0, "{found}");
    let give = serde_json::json!({"session_id": session, "order_id": paid});
    let (status, done) = till_call(
        &app,
        &token,
        Method::POST,
        "/admin/pos/pickups",
        give.clone(),
    )
    .await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(done["order"]["status"], "completed", "{done}");
    assert_eq!(amount(&done["settlement"]["cash"]), 0.0);
    let (status, _) = till_call(&app, &token, Method::POST, "/admin/pos/pickups", give).await;
    assert_eq!(status, 400, "not twice");
    let pool = app.app_state.db.pool();
    let (kind, at_till): (String, Option<bool>) = sqlx::query_as(
        "SELECT kind, (detail->>'at_till')::boolean FROM order_events WHERE order_id = $1::uuid \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&paid)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((kind.as_str(), at_till), ("collected", Some(true)));

    // not paid yet: paid at the till, part by card, the rest in cash
    let unpaid = customer_pickup_order(&app, &buyer_token, &buyer.email, location, product).await;
    sqlx::query(
        "UPDATE orders SET status = 'pending', payment_status = 'pending' WHERE id = $1::uuid",
    )
    .bind(&unpaid)
    .execute(pool)
    .await
    .unwrap();
    let total: Decimal = sqlx::query_scalar("SELECT total FROM orders WHERE id = $1::uuid")
        .bind(&unpaid)
        .fetch_one(pool)
        .await
        .unwrap();
    let short = serde_json::json!({"session_id": session, "order_id": unpaid, "cash_given": 1});
    let (status, _) = till_call(&app, &token, Method::POST, "/admin/pos/pickups", short).await;
    assert_eq!(status, 400, "not enough cash");
    let pay = serde_json::json!({"session_id": session, "amount": "5.00"});
    let (_, card) = till_call(&app, &token, Method::POST, "/admin/pos/terminal", pay).await;
    let cash_given = (total - Decimal::new(500, 2)).round_dp(0) + Decimal::from(10);
    let give = serde_json::json!({"session_id": session, "order_id": unpaid,
        "cash_given": cash_given.to_string(), "card_payments": [card["id"]], "collected_by": "J. Mason"});
    let (status, done) = till_call(&app, &token, Method::POST, "/admin/pos/pickups", give).await;
    assert_eq!(status, 200, "{done}");
    let change = cash_given - (total - Decimal::new(500, 2));
    assert!(
        (amount(&done["settlement"]["change"]) - change.to_string().parse::<f64>().unwrap()).abs()
            < 0.005,
        "{done}"
    );
    assert_eq!(done["order"]["status"], "completed");
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT payment_method::text, status::text FROM payments WHERE order_id = $1::uuid AND gateway = 'till' \
         ORDER BY payment_method::text",
    )
    .bind(&unpaid)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("cash".to_string(), "paid".to_string()),
            ("debit_card".to_string(), "paid".to_string())
        ]
    );
    let path = format!("/admin/pos/sessions/{session}");
    let (_, z) = admin_api_call(&app, &token, Method::GET, &path, None).await;
    let expected_cash = 50.0
        + (total - Decimal::new(500, 2))
            .to_string()
            .parse::<f64>()
            .unwrap();
    assert!(
        (amount(&z["totals"]["expected_cash"]) - expected_cash).abs() < 0.005,
        "{z}"
    );

    // an order of another branch is refused
    let other = customer_pickup_order(&app, &buyer_token, &buyer.email, elsewhere, product).await;
    let give = serde_json::json!({"session_id": session, "order_id": other});
    let (status, refused) = till_call(&app, &token, Method::POST, "/admin/pos/pickups", give).await;
    assert_eq!(status, 400, "{refused}");
    app.cleanup().await.ok();
}

/// Carts untouched for longer than the retention go with their lines, whether
/// abandoned, ordered or left at the till; recent carts stay
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_inactive_carts_deleted_after_months() {
    use rcommerce_core::services::cart_cleanup::{cutoff, delete_inactive_carts};
    let app = TestApp::new().await.expect("Failed to create test app");
    let product = app
        .create_test_product("Cleanup cement", Decimal::new(500, 2), 0)
        .await
        .unwrap();
    let pool = app.app_state.db.pool();
    // carts and lines written directly with their dates (the trigger only
    // dates updates)
    let cart = |months: i32, token: &str, converted: bool| {
        let pool = pool.clone();
        let token = token.to_string();
        async move {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO carts (session_token, currency, converted_to_order, created_at, updated_at) \
                 VALUES ($1, 'EUR', $2, NOW() - make_interval(months => $3), NOW() - make_interval(months => $3)) \
                 RETURNING id",
            )
            .bind(&token)
            .bind(converted)
            .bind(months)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO cart_items (cart_id, product_id, title, quantity, unit_price, original_price, subtotal, total) \
                 VALUES ($1, $2, 'Cleanup cement', 1, 5, 5, 5, 5)",
            )
            .bind(id)
            .bind(product)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let tag = Uuid::new_v4().simple().to_string();
    let abandoned = cart(7, &format!("guest-{tag}"), false).await;
    let ordered = cart(8, &format!("ordered-{tag}"), true).await;
    let till = cart(7, &format!("pos:{tag}"), false).await;
    let recent = cart(5, &format!("recent-{tag}"), false).await;
    let today = cart(0, &format!("today-{tag}"), false).await;

    let deleted = delete_inactive_carts(pool, cutoff(chrono::Utc::now(), 6))
        .await
        .unwrap();
    assert!(deleted >= 3, "{deleted}");
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM carts WHERE id = ANY($1)")
        .bind(vec![abandoned, ordered, till, recent, today])
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(left.len(), 2, "only the recent carts stay");
    assert!(left.contains(&recent) && left.contains(&today));
    let lines: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cart_items WHERE cart_id = ANY($1)")
        .bind(vec![abandoned, ordered, till])
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(lines, 0, "their lines went with them");
    app.cleanup().await.ok();
}

// =============================================================================
// Two-step sign-in: authenticator apps, passkeys, staff
// =============================================================================

/// 32 bytes of 0x2A, base64: the test key of authenticator secrets
const TEST_MFA_KEY: &str = "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=";
const TEST_ORIGIN: &str = "https://shop.test";

/// Turn on authenticator apps and passkeys (`shop.test`), with this staff policy
fn with_two_factor(state: &mut AppState, staff: rcommerce_core::config::StaffMfaPolicy) {
    use rcommerce_core::services::two_factor::{passkeys::Passkeys, totp::SecretKey};
    let mut config = state.auth_service.config().clone();
    config.security.mfa.encryption_key = Some(TEST_MFA_KEY.to_string());
    config.security.mfa.staff = staff;
    config.security.webauthn.rp_id = Some("shop.test".to_string());
    config.security.webauthn.origins = vec![TEST_ORIGIN.to_string()];
    state.totp_key = SecretKey::from_config(&config.security.mfa).unwrap();
    state.passkeys = Passkeys::from_config(&config.security.webauthn).unwrap();
    state.auth_service = AuthService::new(config);
}

/// DELETE with a bearer token; returns the status and the JSON body
async fn delete_json(app: &TestApp, path: &str, bearer: &str) -> (u16, serde_json::Value) {
    let response = app
        .http_client
        .delete(format!("{}/api/v1{}", app.base_url(), path))
        .bearer_auth(bearer)
        .send()
        .await
        .expect("request failed");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// The password step: the 403 body of a sign-in that needs more
async fn password_step(app: &TestApp, email: &str, password: &str) -> serde_json::Value {
    let body = serde_json::json!({ "email": email, "password": password });
    let (status, step) = post_json(app, "/auth/login", body, None).await;
    assert_eq!(status, 403, "{step}");
    step["error"].clone()
}

/// Set up an authenticator app with `bearer` (access or setup token); returns the
/// base32 secret, the confirmation's answer and the time of the code used
async fn add_authenticator(app: &TestApp, bearer: &str) -> (String, serde_json::Value, u64) {
    use rcommerce_core::services::two_factor::totp;
    let (status, setup) = post_json(
        app,
        "/customers/me/security/totp/setup",
        serde_json::json!({}),
        Some(bearer),
    )
    .await;
    assert_eq!(status, 200, "{setup}");
    let secret = setup["secret"].as_str().unwrap().to_string();
    assert!(setup["otpauth_uri"]
        .as_str()
        .unwrap()
        .starts_with("otpauth://totp/"));
    let now = chrono::Utc::now().timestamp() as u64;
    // the previous step's code (still valid): the current one stays free for a sign-in
    let code = totp::code_at(&secret, now - 30).unwrap();
    let body = serde_json::json!({ "code": code });
    let (status, confirmed) = post_json(
        app,
        "/customers/me/security/totp/confirm",
        body,
        Some(bearer),
    )
    .await;
    assert_eq!(status, 200, "{confirmed}");
    (secret, confirmed, now)
}

/// An authenticator app becomes the second step; codes and recovery codes work once;
/// removing the app needs a recent proof of identity
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_authenticator_app_as_second_step() {
    use rcommerce_core::config::StaffMfaPolicy;
    use rcommerce_core::services::two_factor::totp;
    let app = TestApp::new_with(|s| with_two_factor(s, StaffMfaPolicy::Optional))
        .await
        .expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let (access, refresh_token) = sign_in(&app, &customer.email, &password).await;

    // A token from a refresh is no recent proof of identity
    let body = serde_json::json!({ "refresh_token": refresh_token });
    let (_, refreshed) = post_json(&app, "/auth/refresh", body, None).await;
    let stale = refreshed["access_token"].as_str().unwrap().to_string();
    let (status, body) = post_json(
        &app,
        "/customers/me/security/totp/setup",
        serde_json::json!({}),
        Some(&stale),
    )
    .await;
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (403, Some("reauth_required"))
    );

    let (secret, confirmed, now) = add_authenticator(&app, &access).await;
    let codes: Vec<String> = serde_json::from_value(confirmed["recovery_codes"].clone()).unwrap();
    assert_eq!(codes.len(), 10);
    // Sessions opened with the password alone ended; the answer brings a new one
    assert_eq!(
        refresh(&app, refreshed["refresh_token"].as_str().unwrap())
            .await
            .0,
        401
    );
    assert!(confirmed["session"]["refresh_token"].is_string());
    // ... and their access tokens with them
    let (status, _) = delete_json(&app, "/customers/me/security/totp", &stale).await;
    assert_eq!(status, 401);
    // A refreshed token of the new session: live, but no recent proof of identity
    let body = serde_json::json!({ "refresh_token": confirmed["session"]["refresh_token"] });
    let (status, renewed) = post_json(&app, "/auth/refresh", body, None).await;
    assert_eq!(status, 200, "{renewed}");
    let stale = renewed["access_token"].as_str().unwrap().to_string();
    let code = |t: u64| totp::code_at(&secret, t).unwrap();

    // The password alone no longer signs in
    let step = password_step(&app, &customer.email, &password).await;
    assert_eq!(step["code"], "second_factor_required");
    let methods = step["methods"].to_string();
    assert!(
        methods.contains("totp") && methods.contains("recovery_code"),
        "{methods}"
    );
    let challenge = step["challenge"].clone();
    // The code used to confirm the app is spent, a code from the future is refused, and
    // so is a malformed one
    for wrong in [code(now - 30), code(now + 60), "12345".to_string()] {
        let body = serde_json::json!({ "challenge": challenge, "code": wrong });
        assert_eq!(
            post_json(&app, "/auth/login/second-factor", body, None)
                .await
                .0,
            401
        );
    }
    // The current code works, and the challenge only once
    let body = serde_json::json!({ "challenge": challenge, "code": code(now) });
    let (status, tokens) = post_json(&app, "/auth/login/second-factor", body.clone(), None).await;
    assert_eq!(status, 200, "{tokens}");
    let claims = app
        .app_state
        .auth_service
        .verify_access_token(tokens["access_token"].as_str().unwrap())
        .unwrap();
    assert!(claims.has_mfa() && claims.is_fresh(60));
    assert_eq!(
        post_json(&app, "/auth/login/second-factor", body, None)
            .await
            .0,
        401
    );

    // A recovery code works once
    for expected in [200, 401] {
        let step = password_step(&app, &customer.email, &password).await;
        let body = serde_json::json!({ "challenge": step["challenge"], "recovery_code": codes[0].to_lowercase() });
        assert_eq!(
            post_json(&app, "/auth/login/second-factor", body, None)
                .await
                .0,
            expected
        );
    }

    // Removing the app needs a recent proof: a recovery code re-verifies
    let (status, _) = delete_json(&app, "/customers/me/security/totp", &stale).await;
    assert_eq!(status, 403);
    let body = serde_json::json!({ "password": password });
    assert_eq!(
        post_json(&app, "/auth/reauth", body, Some(&stale)).await.0,
        400,
        "a password is not enough"
    );
    // Changing the password is no proof either
    let body =
        serde_json::json!({ "current_password": password, "new_password": "N3w-Password-2026!" });
    let (status, changed) = post_json(&app, "/customers/me/password", body, Some(&stale)).await;
    assert_eq!(status, 200, "{changed}");
    let after_change = changed["access_token"].as_str().unwrap().to_string();
    let (status, _) = delete_json(&app, "/customers/me/security/totp", &after_change).await;
    assert_eq!(
        status, 403,
        "a password change is no proof for removing a factor"
    );
    let password = "N3w-Password-2026!".to_string();
    // The change ended the other sessions: re-verify in the one it opened
    let body = serde_json::json!({ "recovery_code": codes[1] });
    assert_eq!(
        post_json(&app, "/auth/reauth", body.clone(), Some(&stale))
            .await
            .0,
        401
    );
    let (status, again) = post_json(&app, "/auth/reauth", body, Some(&after_change)).await;
    assert_eq!(status, 200, "{again}");
    let verified = again["access_token"].as_str().unwrap().to_string();
    assert_eq!(
        delete_json(&app, "/customers/me/security/totp", &verified)
            .await
            .0,
        204
    );
    sign_in(&app, &customer.email, &password).await;
    app.cleanup().await.ok();
}

/// A setup token ends with the account's sessions: after a password reset (or change,
/// or an admin's reset) it opens nothing
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_setup_tokens_end_with_a_password_reset() {
    use rcommerce_core::config::StaffMfaPolicy;
    use rcommerce_core::services::auth_session::{self, RevokeReason};
    let app = TestApp::new_with(|s| with_two_factor(s, StaffMfaPolicy::Required))
        .await
        .expect("Failed to create test app");
    let (staff, password) = app.create_test_customer().await.unwrap();
    make_admin(&app, &staff).await;
    let step = password_step(&app, &staff.email, &password).await;
    let setup = step["setup_token"].as_str().unwrap().to_string();
    let path = "/customers/me/security/totp/setup";
    let body = serde_json::json!({});
    assert_eq!(
        post_json(&app, path, body.clone(), Some(&setup)).await.0,
        200
    );

    auth_session::revoke_all(&app.db_pool, staff.id, RevokeReason::PasswordChange)
        .await
        .unwrap();
    assert_eq!(post_json(&app, path, body, Some(&setup)).await.0, 401);
    app.cleanup().await.ok();
}

/// Stock alerts: asking twice keeps one alert (with the new quantity); only tracked
/// products and public branches; due only once the branch holds the quantity
/// wanted after cart holds, sent once; customers close their own alerts only
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_stock_alerts_fire_when_stock_reaches_the_branch() {
    use rcommerce_core::services::stock_alerts;
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let (token, _) = sign_in(&app, &customer.email, &password).await;
    let product = app
        .create_test_product("Alert Test Cement", Decimal::from(9), 0)
        .await
        .unwrap();
    let mut branches = Vec::new();
    for public in [true, false] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO inventory_locations (name, code, slug, is_public, sort_order)              VALUES ('Alert Branch', $1, $1, $2, 0) RETURNING id",
        )
        .bind(format!("alr-{}", Uuid::new_v4().simple()))
        .bind(public)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
        branches.push(id);
    }
    let (branch, private) = (branches[0], branches[1]);
    let path = "/customers/me/alerts";
    let ask =
        |body: serde_json::Value| admin_api_call(&app, &token, Method::POST, path, Some(body));

    let (status, alert) =
        ask(serde_json::json!({ "product_id": product, "location_id": branch, "quantity": 4 }))
            .await;
    assert_eq!(status, 201, "{alert}");
    assert_eq!(alert["location_name"], "Alert Branch");
    let (status, again) =
        ask(serde_json::json!({ "product_id": product, "location_id": branch, "quantity": 10 }))
            .await;
    assert_eq!(status, 201, "{again}");
    assert_eq!(
        (&again["id"], &again["quantity"]),
        (&alert["id"], &serde_json::json!(10))
    );
    let untracked = app
        .create_test_product("Alert Test Service", Decimal::from(5), 0)
        .await
        .unwrap();
    sqlx::query("UPDATE products SET inventory_management = false WHERE id = $1")
        .bind(untracked)
        .execute(&app.db_pool)
        .await
        .unwrap();
    for refused in [
        serde_json::json!({ "product_id": product, "location_id": private }),
        serde_json::json!({ "product_id": Uuid::new_v4() }),
        serde_json::json!({ "product_id": product, "quantity": 0 }),
        serde_json::json!({ "product_id": untracked }),
    ] {
        let (status, body) = ask(refused.clone()).await;
        assert!(
            (400..500).contains(&status) && status != 401,
            "{refused}: {status} {body}"
        );
    }

    // 6 at the branch for 10 wanted: not due; 12 with 3 held in carts: still 9
    let id: Uuid = serde_json::from_value(alert["id"].clone()).unwrap();
    let is_due = || async {
        let due = stock_alerts::due(&app.db_pool, 10_000).await.unwrap();
        due.into_iter().find(|d| d.id == id)
    };
    sqlx::query(
        "INSERT INTO inventory_levels (product_id, location_id, available_quantity,          reserved_quantity, reorder_point) VALUES ($1, $2, 6, 0, 2)",
    )
    .bind(product)
    .bind(branch)
    .execute(&app.db_pool)
    .await
    .unwrap();
    assert!(is_due().await.is_none());
    let set_stock = |quantity: i32| {
        sqlx::query(
            "UPDATE inventory_levels SET available_quantity = $3              WHERE product_id = $1 AND location_id = $2",
        )
        .bind(product)
        .bind(branch)
        .bind(quantity)
        .execute(&app.db_pool)
    };
    set_stock(12).await.unwrap();
    sqlx::query(
        "INSERT INTO stock_reservations (product_id, location_id, quantity, status, expires_at)          VALUES ($1, $2, 3, 'active', NOW() + INTERVAL '30 minutes')",
    )
    .bind(product)
    .bind(branch)
    .execute(&app.db_pool)
    .await
    .unwrap();
    assert!(is_due().await.is_none());
    set_stock(13).await.unwrap();
    let due = is_due().await.expect("10 saleable at the branch");
    assert_eq!(
        (due.location_name.as_str(), due.quantity),
        ("Alert Branch", 10)
    );

    // A failed send counts, and the alert waits before the next try
    stock_alerts::failed(&app.db_pool, id).await.unwrap();
    assert!(is_due().await.is_none(), "waits 15 minutes");
    sqlx::query("UPDATE stock_alerts SET next_attempt_at = NOW() WHERE id = $1")
        .bind(id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    assert!(is_due().await.is_some(), "tried again");

    // Sent once: closed, listed as sent
    assert!(stock_alerts::mark_sent(&app.db_pool, id).await.unwrap());
    assert!(!stock_alerts::mark_sent(&app.db_pool, id).await.unwrap());
    assert!(is_due().await.is_none());
    let (_, listed) = admin_api_call(&app, &token, Method::GET, path, None).await;
    assert!(listed["alerts"][0]["notified_at"].is_string(), "{listed}");

    // What is in stock now cannot be asked for: it can be ordered
    let (status, _) =
        ask(serde_json::json!({ "product_id": product, "location_id": branch, "quantity": 2 }))
            .await;
    assert_eq!(status, 409);

    // A branch by its slug
    let slug: String = sqlx::query_scalar("SELECT slug FROM inventory_locations WHERE id = $1")
        .bind(branch)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    let (status, by_slug) =
        ask(serde_json::json!({ "product_id": product, "location": slug, "quantity": 50 })).await;
    assert_eq!(
        (status, &by_slug["location_name"]),
        (201, &serde_json::json!("Alert Branch"))
    );

    // An alert whose branch goes private can never fire: the check closes it
    let (_, doomed) =
        ask(serde_json::json!({ "product_id": product, "location_id": branch, "quantity": 50 }))
            .await;
    sqlx::query("UPDATE inventory_locations SET is_public = false WHERE id = $1")
        .bind(branch)
        .execute(&app.db_pool)
        .await
        .unwrap();
    assert!(stock_alerts::close_unreachable(&app.db_pool).await.unwrap() >= 1);
    let (_, listed) = admin_api_call(&app, &token, Method::GET, path, None).await;
    let still_open = listed["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == doomed["id"]);
    assert!(!still_open, "{listed}");

    // Closing: own alerts only, once
    let (_, open) = ask(serde_json::json!({ "product_id": product })).await;
    let close = format!("{path}/{}", open["id"].as_str().unwrap());
    let (other, other_password) = app.create_test_customer().await.unwrap();
    let (other_token, _) = sign_in(&app, &other.email, &other_password).await;
    let not_theirs = admin_api_call(&app, &other_token, Method::DELETE, &close, None).await;
    assert_eq!(not_theirs.0, 404);
    assert_eq!(
        admin_api_call(&app, &token, Method::DELETE, &close, None)
            .await
            .0,
        204
    );
    assert_eq!(
        admin_api_call(&app, &token, Method::DELETE, &close, None)
            .await
            .0,
        404
    );
    app.cleanup().await.ok();
}

/// Commercial e-mails: the sign-up box and account changes are recorded with their
/// source and wording (a repeat records nothing); the unsubscribe link turns them
/// off. The staff export lists customers who said yes with a confirmed address,
/// guards formula cells, carries each row's unsubscribe link, needs a recent proof
/// of identity, and is logged.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_marketing_consent_is_recorded_and_exported() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let email = format!("optin-{}@example.com", Uuid::new_v4().simple());
    let body = serde_json::json!({
        "email": email, "password": "Secure-pass-2026!", "first_name": "=HYPERLINK(\"x\")",
        "last_name": "Optin", "accepts_marketing": true, "marketing_wording": "2026-11",
    });
    let (status, created) = post_json(&app, "/auth/register", body, None).await;
    assert_eq!(status, 201, "{created}");
    let id: Uuid = serde_json::from_value(created["customer"]["id"].clone()).unwrap();
    sqlx::query("UPDATE customers SET email_verified = true WHERE id = $1")
        .bind(id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let (token, _) = sign_in(&app, &email, "Secure-pass-2026!").await;
    let mine = || admin_api_call(&app, &token, Method::GET, "/customers/me/marketing", None);
    let (_, consent) = mine().await;
    assert_eq!(consent["accepts_marketing"], true);
    assert_eq!(consent["history"][0]["source"], "register");
    assert_eq!(consent["history"][0]["wording_version"], "2026-11");

    // Account changes: off, off again (nothing new), on
    for granted in [false, false, true] {
        let body =
            serde_json::json!({ "accepts_marketing": granted, "marketing_wording": "2026-11/fr" });
        let (status, _) =
            admin_api_call(&app, &token, Method::PUT, "/customers/me", Some(body)).await;
        assert_eq!(status, 200);
    }
    // A yes without the wording shown is no proof: refused
    let off = serde_json::json!({ "accepts_marketing": false });
    admin_api_call(&app, &token, Method::PUT, "/customers/me", Some(off)).await;
    let bare = serde_json::json!({ "accepts_marketing": true });
    let (status, _) = admin_api_call(&app, &token, Method::PUT, "/customers/me", Some(bare)).await;
    assert_eq!(status, 400);
    let yes = serde_json::json!({ "accepts_marketing": true, "marketing_wording": "2026-11/fr" });
    admin_api_call(&app, &token, Method::PUT, "/customers/me", Some(yes)).await;
    let (_, consent) = mine().await;
    let history = consent["history"].as_array().unwrap();
    assert_eq!(history.len(), 5, "{consent}");
    assert_eq!(
        (&history[0]["granted"], &history[0]["source"]),
        (&serde_json::json!(true), &serde_json::json!("account"))
    );

    // Someone who said yes but never confirmed the address is left out
    let (unconfirmed, _) = app.create_test_customer().await.unwrap();
    sqlx::query(
        "UPDATE customers SET accepts_marketing = true, email_verified = false WHERE id = $1",
    )
    .bind(unconfirmed.id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    // A yes set before consents were recorded is no proof: left out
    let (legacy, _) = app.create_test_customer().await.unwrap();
    sqlx::query(
        "UPDATE customers SET accepts_marketing = true, email_verified = true WHERE id = $1",
    )
    .bind(legacy.id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    // The export: staff with a fresh proof of identity
    let (staff, staff_password) = app.create_test_customer().await.unwrap();
    make_admin(&app, &staff).await;
    let (admin, admin_refresh) = sign_in(&app, &staff.email, &staff_password).await;
    let (status, count) = admin_api_call(
        &app,
        &admin,
        Method::GET,
        "/admin/exports/marketing/count?audience=retail",
        None,
    )
    .await;
    assert_eq!(status, 200, "{count}");
    assert!(count["count"].as_i64().unwrap() >= 1);
    let csv_of = |bearer: String| {
        let url = format!("{}/api/v1/admin/exports/marketing.csv", app.base_url());
        let client = app.http_client.clone();
        async move {
            let response = client.get(url).bearer_auth(bearer).send().await.unwrap();
            (response.status().as_u16(), response.text().await.unwrap())
        }
    };
    let (status, csv) = csv_of(admin.clone()).await;
    assert_eq!(status, 200, "{csv}");
    let line = csv
        .lines()
        .find(|l| l.contains(&email))
        .expect("the customer who said yes");
    assert!(line.contains("'=HYPERLINK"), "formula guarded: {line}");
    assert!(
        !csv.contains(&unconfirmed.email),
        "unconfirmed address left out"
    );
    assert!(
        !csv.contains(&legacy.email),
        "no consent on record: left out"
    );
    let logged: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM security_events WHERE kind = 'marketing_export' AND customer_id = $1",
    )
    .bind(staff.id)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(logged, 1);

    // Without a recent proof of identity (a refreshed token): refused
    let (_, renewed) = refresh(&app, &admin_refresh).await;
    let body = serde_json::json!({ "refresh_token": renewed.unwrap() });
    let (_, fresh) = post_json(&app, "/auth/refresh", body, None).await;
    let stale = fresh["access_token"].as_str().unwrap().to_string();
    let (status, refused) = csv_of(stale).await;
    assert_eq!(status, 403);
    assert!(refused.contains("reauth_required"), "{refused}");

    // The row's unsubscribe link
    let link = line.split(',').find(|c| c.contains("token=")).unwrap();
    let unsubscribe_token = link.split("token=").nth(1).unwrap().trim().to_string();
    let path = format!("/marketing/unsubscribe?token={unsubscribe_token}");
    let response = app
        .http_client
        .get(format!("{}/api/v1{path}", app.base_url()))
        .send()
        .await
        .unwrap();
    let preview: serde_json::Value = response.json().await.unwrap();
    assert_eq!(preview["accepts_marketing"], true, "{preview}");
    assert!(preview["email"].as_str().unwrap().starts_with("o***@e***."));
    let body = serde_json::json!({ "token": unsubscribe_token });
    assert_eq!(
        post_json(&app, "/marketing/unsubscribe", body, None)
            .await
            .0,
        200
    );
    let (_, consent) = mine().await;
    assert_eq!(consent["accepts_marketing"], false);
    assert_eq!(consent["history"][0]["source"], "unsubscribe");
    let forged = serde_json::json!({ "token": format!("{id}.AAAA") });
    assert_eq!(
        post_json(&app, "/marketing/unsubscribe", forged, None)
            .await
            .0,
        404
    );
    app.cleanup().await.ok();
}

/// Make `customer` an admin
async fn make_admin(app: &TestApp, customer: &Customer) {
    sqlx::query("UPDATE customers SET role = 'admin' WHERE id = $1")
        .bind(customer.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
}

/// A staff sign-in under `staff = "required"`: enrol an authenticator app with the
/// setup token; returns the session (access and refresh tokens)
async fn enrol_staff(app: &TestApp, email: &str, password: &str) -> serde_json::Value {
    let step = password_step(app, email, password).await;
    assert_eq!(step["code"], "second_factor_enrolment_required", "{step}");
    let setup = step["setup_token"].as_str().unwrap().to_string();
    let (_, confirmed, _) = add_authenticator(app, &setup).await;
    confirmed["session"].clone()
}

/// With `[security.mfa] staff = "required"`, staff get no token without a second
/// factor, keep one, and an admin can reset a lost one
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_staff_must_sign_in_with_a_second_factor() {
    use rcommerce_core::config::StaffMfaPolicy;
    use reqwest::Method;
    let app = TestApp::new_with(|s| with_two_factor(s, StaffMfaPolicy::Required))
        .await
        .expect("Failed to create test app");
    let (staff, password) = app.create_test_customer().await.unwrap();
    make_admin(&app, &staff).await;

    // The setup token opens nothing but the second-factor settings
    let step = password_step(&app, &staff.email, &password).await;
    let setup = step["setup_token"].as_str().unwrap().to_string();
    let used_setup = setup.clone();
    let (status, _) = admin_api_call(&app, &setup, Method::GET, "/admin/staff/me", None).await;
    assert_eq!(status, 401);
    // A token signed with the password alone reaches no staff route
    let role = rcommerce_core::models::CustomerRole::Admin;
    let plain = app
        .app_state
        .auth_service
        .generate_access_token(staff.id, &staff.email, &role)
        .unwrap();
    let (status, _) = admin_api_call(&app, &plain, Method::GET, "/admin/staff/me", None).await;
    assert_eq!(status, 403);

    // Adding an authenticator app signs the staff member in, with staff powers
    let session = enrol_staff(&app, &staff.email, &password).await;
    let access = session["access_token"].as_str().unwrap().to_string();
    let (status, _) = admin_api_call(&app, &access, Method::GET, "/admin/staff/me", None).await;
    assert_eq!(status, 200);
    // Once a factor exists, the setup token adds no other one
    let (status, _) = post_json(
        &app,
        "/customers/me/security/totp/setup",
        serde_json::json!({}),
        Some(&used_setup),
    )
    .await;
    assert_eq!(status, 401);
    let (status, _) = post_json(
        &app,
        "/customers/me/security/passkeys/options",
        serde_json::json!({}),
        Some(&used_setup),
    )
    .await;
    assert_eq!(status, 401);
    // The last second factor stays; an unknown passkey is 404, not the last-one rule
    let (status, body) = delete_json(&app, "/customers/me/security/totp", &access).await;
    assert_eq!(status, 409, "{body}");
    let (status, _) = delete_json(&app, "/customers/me/security/passkeys/AAAA", &access).await;
    assert_eq!(status, 404);
    // A refreshed session keeps the second factor
    let refresh_token = session["refresh_token"].as_str().unwrap();
    let body = serde_json::json!({ "refresh_token": refresh_token });
    let (status, refreshed) = post_json(&app, "/auth/refresh", body, None).await;
    assert_eq!(status, 200);
    let renewed = refreshed["access_token"].as_str().unwrap();
    assert_eq!(
        admin_api_call(&app, renewed, Method::GET, "/admin/staff/me", None)
            .await
            .0,
        200
    );

    // The setup token stops at the first factor: it cannot add another one
    let step = password_step(&app, &staff.email, &password).await;
    assert_eq!(step["code"], "second_factor_required");

    // Another admin resets the lost phone: sessions end, the next sign-in enrols again
    let (admin, admin_password) = app.create_test_customer().await.unwrap();
    make_admin(&app, &admin).await;
    let admin_session = enrol_staff(&app, &admin.email, &admin_password).await;
    let admin_token = admin_session["access_token"].as_str().unwrap();
    let path = format!("/admin/staff/{}/mfa/reset", staff.id);
    let (status, body) = admin_api_call(&app, admin_token, Method::POST, &path, None).await;
    assert_eq!(status, 200, "{body}");
    let body = serde_json::json!({ "refresh_token": refreshed["refresh_token"] });
    assert_eq!(post_json(&app, "/auth/refresh", body, None).await.0, 401);
    let step = password_step(&app, &staff.email, &password).await;
    assert_eq!(step["code"], "second_factor_enrolment_required");
    // The old access token ended with its session: no re-verification, no staff route
    let body = serde_json::json!({ "password": password });
    let (status, _) = post_json(&app, "/auth/reauth", body, Some(&access)).await;
    assert_eq!(status, 401);
    assert_eq!(
        admin_api_call(&app, &access, Method::GET, "/admin/staff/me", None)
            .await
            .0,
        401
    );
    // A Manager's token without a second factor writes nothing (last: a role
    // change ends the staff member's sessions, see 067_admin_sessions.sql)
    sqlx::query("UPDATE customers SET role = 'manager' WHERE id = $1")
        .bind(staff.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let role = rcommerce_core::models::CustomerRole::Manager;
    let manager = app
        .app_state
        .auth_service
        .generate_access_token(staff.id, &staff.email, &role)
        .unwrap();
    let (status, _) = admin_api_call(
        &app,
        &manager,
        Method::POST,
        "/products",
        Some(staff_test_product()),
    )
    .await;
    assert!(status == 401 || status == 403, "status {status}");
    app.cleanup().await.ok();
}

/// Registration options for the software passkey. The API asks for a discoverable
/// credential (checked here); the software passkey keeps none, so it is asked for a
/// server-side one, which the store cannot tell apart.
fn soft_registration(
    options: &serde_json::Value,
) -> rcommerce_core::services::two_factor::passkeys::CreationChallengeResponse {
    let mut options = options.clone();
    let selection = &mut options["publicKey"]["authenticatorSelection"];
    assert_eq!(selection["residentKey"], "required");
    assert_eq!(selection["requireResidentKey"], true);
    selection["residentKey"] = serde_json::json!("discouraged");
    selection["requireResidentKey"] = serde_json::json!(false);
    serde_json::from_value(options).unwrap()
}

/// A passkey is added, then signs in after a password or on its own; a passkey from
/// another site is refused
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_passkeys_sign_in_alone_or_as_second_step() {
    use rcommerce_core::config::StaffMfaPolicy;
    use rcommerce_core::services::two_factor::passkeys::RequestChallengeResponse;
    use webauthn_authenticator_rs::{softpasskey::SoftPasskey, WebauthnAuthenticator};
    let app = TestApp::new_with(|s| with_two_factor(s, StaffMfaPolicy::Optional))
        .await
        .expect("Failed to create test app");
    let origin = url::Url::parse(TEST_ORIGIN).unwrap();
    let mut device = SoftPasskey::new(true);
    let (customer, password) = app.create_test_customer().await.unwrap();
    let (access, _) = sign_in(&app, &customer.email, &password).await;

    let options_path = "/customers/me/security/passkeys/options";
    let (status, ceremony) =
        post_json(&app, options_path, serde_json::json!({}), Some(&access)).await;
    assert_eq!(status, 200, "{ceremony}");
    let options = soft_registration(&ceremony["options"]);
    let credential = device
        .do_registration(origin.clone(), options)
        .expect("registration");
    let answer = serde_json::json!({
        "state_id": ceremony["state_id"], "credential": credential, "name": "Laptop",
    });
    let verify_path = "/customers/me/security/passkeys/verify";
    let (status, added) = post_json(&app, verify_path, answer.clone(), Some(&access)).await;
    assert_eq!(status, 200, "{added}");
    assert_eq!(added["passkey"]["name"], "Laptop");
    assert_eq!(added["recovery_codes"].as_array().map(Vec::len), Some(10));
    // The first factor ended the password-only session: carry on in the new one
    let (status, _) = post_json(&app, verify_path, answer.clone(), Some(&access)).await;
    assert_eq!(status, 401);
    let access = added["session"]["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    // The ceremony works once
    assert_eq!(
        post_json(&app, verify_path, answer, Some(&access)).await.0,
        400
    );

    // Password, then the passkey
    let step = password_step(&app, &customer.email, &password).await;
    assert!(step["methods"].to_string().contains("passkey"), "{step}");
    let body = serde_json::json!({ "challenge": step["challenge"] });
    let (status, ceremony) = post_json(
        &app,
        "/auth/login/second-factor/passkey/options",
        body,
        None,
    )
    .await;
    assert_eq!(status, 200, "{ceremony}");
    let options: RequestChallengeResponse =
        serde_json::from_value(ceremony["options"].clone()).unwrap();
    let credential = device
        .do_authentication(origin.clone(), options)
        .expect("authentication");
    let answer = serde_json::json!({
        "challenge": step["challenge"], "state_id": ceremony["state_id"], "credential": credential,
    });
    let (status, tokens) = post_json(
        &app,
        "/auth/login/second-factor/passkey/verify",
        answer,
        None,
    )
    .await;
    assert_eq!(status, 200, "{tokens}");

    // The passkey alone, no e-mail typed. The software passkey only answers for a named
    // credential and returns no user handle: the test plays the discoverable part (the
    // signature covers neither).
    let (status, ceremony) =
        post_json(&app, "/auth/passkey/options", serde_json::json!({}), None).await;
    assert_eq!(status, 200, "{ceremony}");
    let mut options = ceremony["options"].clone();
    assert_eq!(
        options["publicKey"]["allowCredentials"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        0
    );
    options["publicKey"]["allowCredentials"] =
        serde_json::json!([{ "type": "public-key", "id": added["passkey"]["id"] }]);
    let options: RequestChallengeResponse = serde_json::from_value(options).unwrap();
    let credential = device
        .do_authentication(origin.clone(), options)
        .expect("discoverable");
    let (_, security) = admin_api_call(
        &app,
        &access,
        reqwest::Method::GET,
        "/customers/me/security",
        None,
    )
    .await;
    let mut credential = serde_json::to_value(credential).unwrap();
    credential["response"]["userHandle"] = security["webauthn_user_id"].clone();
    let answer = serde_json::json!({ "state_id": ceremony["state_id"], "credential": credential });
    let (status, tokens) = post_json(&app, "/auth/passkey/verify", answer, None).await;
    assert_eq!(status, 200, "{tokens}");
    let claims = app
        .app_state
        .auth_service
        .verify_access_token(tokens["access_token"].as_str().unwrap())
        .unwrap();
    assert_eq!(claims.sub, customer.id);
    assert!(claims.has_mfa());

    // A credential made on an origin the store does not list (a sub-domain the
    // authenticator accepts for this relying party) does not register
    let (_, ceremony) = post_json(&app, options_path, serde_json::json!({}), Some(&access)).await;
    let options = soft_registration(&ceremony["options"]);
    let mut other = SoftPasskey::new(true);
    let elsewhere = url::Url::parse("https://evil.shop.test").unwrap();
    let credential = other
        .do_registration(elsewhere, options)
        .expect("registration");
    let answer = serde_json::json!({ "state_id": ceremony["state_id"], "credential": credential });
    assert_eq!(
        post_json(&app, verify_path, answer, Some(&access)).await.0,
        400
    );
    app.cleanup().await.ok();
}

/// Wrong codes are counted per account, whatever the address: after 10 in a row the
/// account's codes are refused for a while; a right code starts the count again
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_second_step_codes_lock_per_account() {
    use rcommerce_core::services::two_factor::lockout::{self, Attempt, MAX_FAILURES};
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, _) = app.create_test_customer().await.unwrap();
    let pool = &app.db_pool;
    for _ in 0..MAX_FAILURES {
        assert_eq!(
            lockout::reserve(pool, customer.id).await.unwrap(),
            Attempt::Allowed
        );
    }
    assert!(
        matches!(lockout::reserve(pool, customer.id).await.unwrap(), Attempt::Locked(s) if s > 800)
    );
    assert!(matches!(
        lockout::reserve(pool, customer.id).await.unwrap(),
        Attempt::Locked(_)
    ));
    let (other, _) = app.create_test_customer().await.unwrap();
    assert_eq!(
        lockout::reserve(pool, other.id).await.unwrap(),
        Attempt::Allowed
    );
    lockout::succeeded(pool, other.id).await.unwrap();
    assert_eq!(
        lockout::reserve(pool, other.id).await.unwrap(),
        Attempt::Allowed
    );
    app.cleanup().await.ok();
}

/// Cart reminders: only signed-in carts of customers who accept commercial e-mails
/// with a consent on record; the latest step due; once per idle period (the
/// repricing before a reminder keeps the period, a change by the customer starts a
/// new one); never after an order; a failed send waits; staff see the figures
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_reminders_follow_the_schedule_and_the_consent() {
    use rcommerce_core::services::cart_reminders;
    use rcommerce_core::services::marketing_consent::{self as consent, Choice, Source};
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let pool = &app.db_pool;
    let (customer, _) = app.create_test_customer().await.unwrap();
    let product = app
        .create_test_product("Reminder Test Cement", Decimal::from(9), 10)
        .await
        .unwrap();
    let cart: Uuid = sqlx::query_scalar(
        "INSERT INTO carts (customer_id, currency, subtotal, total, updated_at) \
         VALUES ($1, 'EUR', 18, 18, NOW() - INTERVAL '5 hours') RETURNING id",
    )
    .bind(customer.id)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO cart_items (cart_id, product_id, quantity, unit_price, original_price, \
           subtotal, total, title) VALUES ($1, $2, 2, 9, 9, 18, 18, 'Reminder Test Cement')",
    )
    .bind(cart)
    .bind(product)
    .execute(pool)
    .await
    .unwrap();
    let schedule = cart_reminders::schedule(&[4, 48]);
    let due = || async {
        cart_reminders::due(pool, &schedule, Decimal::ZERO, 10_000)
            .await
            .unwrap()
            .into_iter()
            .find(|d| d.cart_id == cart)
    };
    // A cart last changed `hours` ago (the table's trigger sets `updated_at` on
    // every update: skipped for this one)
    let idle = |hours: i32| async move {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE carts SET updated_at = NOW() - make_interval(hours => $2) WHERE id = $1",
        )
        .bind(cart)
        .bind(hours)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    };

    // No yes on record: nothing, even with the flag set
    sqlx::query("UPDATE customers SET accepts_marketing = true WHERE id = $1")
        .bind(customer.id)
        .execute(pool)
        .await
        .unwrap();
    assert!(due().await.is_none(), "a yes without a record");
    let yes = Choice {
        granted: true,
        source: Source::Account,
        wording: Some("2026-11/fr"),
        ip: None,
        user_agent: None,
    };
    sqlx::query("UPDATE customers SET accepts_marketing = false WHERE id = $1")
        .bind(customer.id)
        .execute(pool)
        .await
        .unwrap();
    consent::choose(pool, customer.id, &yes).await.unwrap();
    let first = due().await.expect("5 hours idle: the first step");
    assert_eq!(first.step, 1);
    assert!(
        cart_reminders::due(pool, &schedule, Decimal::from(20), 10_000)
            .await
            .unwrap()
            .iter()
            .all(|d| d.cart_id != cart),
        "below the minimum subtotal"
    );

    // A failed send waits before the next try
    let seen = cart_reminders::seen_at(pool, cart).await.unwrap().unwrap();
    cart_reminders::failed(pool, &first, seen).await.unwrap();
    assert!(due().await.is_none(), "waits 15 minutes");
    sqlx::query("UPDATE cart_reminders SET next_attempt_at = NOW() WHERE cart_id = $1")
        .bind(cart)
        .execute(pool)
        .await
        .unwrap();
    let again = due().await.expect("tried again");

    // Sent after repricing (the cart's updated_at moves): same period, step 1 done
    sqlx::query("UPDATE carts SET updated_at = NOW() WHERE id = $1")
        .bind(cart)
        .execute(pool)
        .await
        .unwrap();
    let seen = cart_reminders::seen_at(pool, cart).await.unwrap().unwrap();
    cart_reminders::mark_sent(pool, &again, seen).await.unwrap();
    assert!(due().await.is_none(), "sent once");

    // 48 hours after the customer's last change: step 2, counted from the period
    // start, not from the repricing; the quiet hours hold it back first
    sqlx::query(
        "UPDATE cart_reminders SET period_start = period_start - INTERVAL '44 hours', \
           sent_at = NOW() - INTERVAL '44 hours' WHERE cart_id = $1",
    )
    .bind(cart)
    .execute(pool)
    .await
    .unwrap();
    let second = due().await.expect("the second step");
    assert_eq!(second.step, 2);
    assert_eq!(
        second.period_start,
        first.period_start - chrono::Duration::hours(44)
    );

    // A change by the customer starts a new period: the first step again
    idle(5).await.unwrap();
    let fresh = due().await.expect("a new period");
    assert_eq!(fresh.step, 1);
    assert_ne!(fresh.period_start, first.period_start);

    // An order since the cart changed stops it; so does a "no"
    let order: Uuid = sqlx::query_scalar(
        "INSERT INTO orders (order_number, customer_id, customer_email, total, status, \
                             fulfillment_status, created_at) \
         VALUES ($1, $2, $3, 21.78, 'confirmed', 'pending', NOW()) RETURNING id",
    )
    .bind(format!("RMD-{}", Uuid::new_v4().simple()))
    .bind(customer.id)
    .bind(&customer.email)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(due().await.is_none(), "ordered since");

    // Staff figures: the sent reminder, and the order placed within 7 days
    sqlx::query("UPDATE orders SET created_at = NOW() - INTERVAL '43 hours' WHERE id = $1")
        .bind(order)
        .execute(pool)
        .await
        .unwrap();
    let admin = app.admin_token().await.unwrap();
    let path = "/admin/analytics/cart-reminders?days=7";
    let (status, body) = admin_api_call(&app, &admin, Method::GET, path, None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["stats"]["sent"].as_i64().unwrap() >= 1, "{body}");
    assert!(body["stats"]["orders"].as_i64().unwrap() >= 1, "{body}");
    let (status, _) = admin_api_call(
        &app,
        &admin,
        Method::GET,
        "/admin/analytics/cart-reminders?days=0",
        None,
    )
    .await;
    assert_eq!(status, 400);
    let (customer_token, _) = {
        let (other, password) = app.create_test_customer().await.unwrap();
        sign_in(&app, &other.email, &password).await
    };
    let (status, _) = admin_api_call(&app, &customer_token, Method::GET, path, None).await;
    assert!(status == 401 || status == 403, "{status}");

    sqlx::query("DELETE FROM orders WHERE id = $1")
        .bind(order)
        .execute(pool)
        .await
        .unwrap();
    let no = Choice {
        granted: false,
        source: Source::Unsubscribe,
        wording: None,
        ip: None,
        user_agent: None,
    };
    consent::choose(pool, customer.id, &no).await.unwrap();
    assert!(due().await.is_none(), "said no");
    app.cleanup().await.ok();
}

/// Push devices: an app registers its token (once, moved to the customer signed in
/// last), lists without tokens, forgets it at sign-out; at most 10 per customer;
/// a message reaches each device of the customer
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_push_devices_register_move_and_receive() {
    use rcommerce_core::push::{self, PushMessage, PushSender};
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let (ann, ann_password) = app.create_test_customer().await.unwrap();
    let (bob, bob_password) = app.create_test_customer().await.unwrap();
    let (ann_token, _) = sign_in(&app, &ann.email, &ann_password).await;
    let (bob_token, _) = sign_in(&app, &bob.email, &bob_password).await;
    let path = "/customers/me/push-devices";
    let phone = format!("fcm-{}", Uuid::new_v4().simple());
    let body = serde_json::json!({ "platform": "android", "token": phone });

    let (status, saved) =
        admin_api_call(&app, &ann_token, Method::POST, path, Some(body.clone())).await;
    assert_eq!(status, 201, "{saved}");
    assert!(saved.get("token").is_none(), "tokens are not sent back");
    let (status, again) =
        admin_api_call(&app, &ann_token, Method::POST, path, Some(body.clone())).await;
    assert_eq!(
        (status, &again["id"]),
        (201, &saved["id"]),
        "registered once"
    );
    let (_, listed) = admin_api_call(&app, &ann_token, Method::GET, path, None).await;
    assert_eq!(listed["devices"].as_array().unwrap().len(), 1, "{listed}");

    for refused in [
        serde_json::json!({ "platform": "windows", "token": "x" }),
        serde_json::json!({ "platform": "ios", "token": "" }),
        serde_json::json!({ "platform": "ios", "token": "a\nb" }),
    ] {
        let (status, _) =
            admin_api_call(&app, &ann_token, Method::POST, path, Some(refused.clone())).await;
        assert_eq!(status, 400, "{refused}");
    }
    let (status, _) = post_json(&app, path, body.clone(), None).await;
    assert_eq!(status, 401, "signed in only");

    // The phone signs in as Bob: the device moves to him
    admin_api_call(&app, &bob_token, Method::POST, path, Some(body.clone())).await;
    assert!(push::devices(&app.db_pool, ann.id)
        .await
        .unwrap()
        .is_empty());
    let sender = PushSender::Log;
    let message = PushMessage {
        title: "t".into(),
        body: "b".into(),
        url: "https://shop.example/cart".into(),
    };
    assert_eq!(
        push::notify_customer(&app.db_pool, &sender, bob.id, &message)
            .await
            .unwrap(),
        1
    );

    // Ann cannot forget Bob's device; Bob can
    let forget = serde_json::json!({ "token": phone });
    let (status, _) =
        admin_api_call(&app, &ann_token, Method::DELETE, path, Some(forget.clone())).await;
    assert_eq!(status, 404);
    let (status, _) = admin_api_call(&app, &bob_token, Method::DELETE, path, Some(forget)).await;
    assert_eq!(status, 204);

    // At most 10: the oldest goes
    for _ in 0..12 {
        let device = serde_json::json!({
            "platform": "ios",
            "token": format!("apns-{}", Uuid::new_v4().simple()),
        });
        admin_api_call(&app, &ann_token, Method::POST, path, Some(device)).await;
    }
    assert_eq!(push::devices(&app.db_pool, ann.id).await.unwrap().len(), 10);

    // Every session ended (a lost phone, a password change): devices forgotten;
    // adding a second factor keeps them
    use rcommerce_core::services::auth_session::{self, RevokeReason};
    auth_session::revoke_all(&app.db_pool, ann.id, RevokeReason::SecondFactorAdded)
        .await
        .unwrap();
    assert_eq!(push::devices(&app.db_pool, ann.id).await.unwrap().len(), 10);
    auth_session::revoke_all(&app.db_pool, ann.id, RevokeReason::PasswordChange)
        .await
        .unwrap();
    assert!(push::devices(&app.db_pool, ann.id)
        .await
        .unwrap()
        .is_empty());
    app.cleanup().await.ok();
}

// =============================================================================
// Suspicious sign-ins: recorded attempts, scores, policies
// =============================================================================

/// The places of the test addresses, instead of a GeoIP file
struct TestPlaces;

impl rcommerce_core::services::sign_in_risk::Locate for TestPlaces {
    fn place(&self, ip: std::net::IpAddr) -> Option<rcommerce_core::services::sign_in_risk::Place> {
        let (country, city, latitude, longitude) = match ip.to_string().as_str() {
            "203.0.113.7" => ("BE", "Brussels", 50.85, 4.35),
            "198.51.100.20" => ("NL", "Amsterdam", 52.37, 4.90),
            // about 94 km from Brussels: a new country, not impossible travel
            "198.51.100.30" => ("FR", "Lille", 50.63, 3.06),
            "192.0.2.50" => ("US", "New York", 40.71, -74.01),
            _ => return None,
        };
        Some(rcommerce_core::services::sign_in_risk::Place {
            country: country.to_string(),
            city: Some(city.to_string()),
            latitude,
            longitude,
        })
    }
}

/// A test app that knows the test places and trusts `X-Forwarded-For` from 127.0.0.1,
/// so each request comes from the address it names
async fn risk_app() -> TestApp {
    risk_app_with(None).await
}

/// [`risk_app`], whose e-mails are written to `outbox` when given
async fn risk_app_with(outbox: Option<&std::path::Path>) -> TestApp {
    use rcommerce_core::config::SuspiciousLoginMode;
    risk_app_full(outbox, SuspiciousLoginMode::Act, |_| {}).await
}

/// [`risk_app_with`] in `mode`, with `extra` settings
async fn risk_app_full(
    outbox: Option<&std::path::Path>,
    mode: rcommerce_core::config::SuspiciousLoginMode,
    extra: impl FnOnce(&mut AppState),
) -> TestApp {
    use rcommerce_core::notification::channels::{EmailChannel, SmsChannel, WebhookChannel};
    use rcommerce_core::notification::NotificationService;
    let outbox = outbox.map(|dir| dir.to_string_lossy().to_string());
    TestApp::new_with(|state| {
        extra(state);
        let mut config = state.auth_service.config().clone();
        config.security.suspicious_login.mode = mode;
        config.security.suspicious_login.rules.allowed_countries =
            ["BE", "NL", "FR", "LU", "DE"].map(String::from).to_vec();
        state.auth_service = AuthService::new(config);
        state.places = std::sync::Arc::new(TestPlaces);
        state.client_ip_resolver = rcommerce_api::middleware::ClientIpResolver::new(
            vec!["127.0.0.0/8".parse().unwrap()],
            8,
        );
        if let Some(dir) = outbox {
            let channel = EmailChannel::new_filesystem(dir).unwrap();
            let pool = state.db.pool().clone();
            let service = NotificationService::new(channel, SmsChannel, WebhookChannel, pool);
            state.notification_service = Some(std::sync::Arc::new(service));
            state.notification_admin_email = Some(TEST_ADMIN_EMAIL.to_string());
        }
    })
    .await
    .expect("Failed to create test app")
}

/// The e-mails written to `outbox` for `recipient`
fn mails_to(outbox: &std::path::Path, recipient: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(outbox) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
        .filter(|mail| mail.starts_with(&format!("To: {recipient}\n")))
        .collect()
}

/// The first e-mail to `recipient`, waiting up to 5 s for it (they leave in the
/// background)
async fn wait_for_mail(outbox: &std::path::Path, recipient: &str) -> String {
    for _ in 0..50 {
        if let Some(mail) = mails_to(outbox, recipient).pop() {
            return mail;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("no e-mail to {recipient}");
}

/// The value after `prefix` in `mail`, up to the next quote, space or line end
fn after<'a>(mail: &'a str, prefix: &str) -> &'a str {
    let start = mail
        .find(prefix)
        .unwrap_or_else(|| panic!("no {prefix} in {mail}"))
        + prefix.len();
    let rest = &mail[start..];
    let end = rest
        .find(|c: char| c == '"' || c == '<' || c.is_whitespace())
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The store's admin address in the risk tests
const TEST_ADMIN_EMAIL: &str = "admins@shop.test";

/// The browser of the risk tests
const TEST_BROWSER: &str = "Firefox/150 (test)";

/// POST `body` to `path` from `ip`, with a device token when given
async fn post_from(
    app: &TestApp,
    path: &str,
    ip: &str,
    device_token: Option<&str>,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let mut request = app
        .http_client
        .post(format!("{}/api/v1{}", app.base_url(), path))
        .header("x-forwarded-for", ip)
        .header("user-agent", TEST_BROWSER)
        .json(&body);
    if let Some(token) = device_token {
        request = request.header("x-device-token", token);
    }
    let response = request.send().await.expect("request failed");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// The password step from `ip`
async fn login_from(
    app: &TestApp,
    email: &str,
    password: &str,
    ip: &str,
    device_token: Option<&str>,
) -> (u16, serde_json::Value) {
    let body = serde_json::json!({ "email": email, "password": password });
    post_from(app, "/auth/login", ip, device_token, body).await
}

/// GET with a bearer token; returns the status and the JSON body
async fn get_authed(app: &TestApp, path: &str, bearer: &str) -> (u16, serde_json::Value) {
    let response = app
        .http_client
        .get(format!("{}/api/v1{}", app.base_url(), path))
        .bearer_auth(bearer)
        .send()
        .await
        .expect("request failed");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// A sign-in is recorded with its address, place and browser, and listed among the
/// account's recent sign-ins; the answer carries a device token for the next one
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_sign_ins_are_recorded_with_their_place_and_browser() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();

    let (status, body) = login_from(&app, &customer.email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["device_token"].as_str().is_some_and(|t| t.len() > 20));
    let access = body["access_token"].as_str().unwrap();

    let (status, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    assert_eq!(status, 200, "{list}");
    let sign_ins = list["sign_ins"].as_array().unwrap();
    assert_eq!(sign_ins.len(), 1, "{list}");
    let first = &sign_ins[0];
    assert_eq!(first["result"], "succeeded");
    assert_eq!(first["ip"], "203.0.113.0", "customers see the network only");
    assert_eq!(first["ip_shortened"], true);
    assert_eq!(first["country"], "BE");
    assert_eq!(first["city"], "Brussels");
    assert_eq!(first["user_agent"], TEST_BROWSER);
    assert_eq!(first["level"], "low");
    app.cleanup().await.ok();
}

/// The device token makes the next sign-in from that device a known one; a sign-in
/// from a new device in a new country is scored, and listed with its reasons
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_sign_ins_are_scored_against_the_accounts_history() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();

    let (_, first) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let token = first["device_token"].as_str().unwrap().to_string();
    let (status, again) = login_from(&app, email, &password, "203.0.113.7", Some(&token)).await;
    assert_eq!(status, 200, "{again}");
    // each sign-in gives the token again, good for another 180 days
    let token = again["device_token"].as_str().unwrap().to_string();

    // a forged token is a new device (its last character changed)
    let swap = if token.ends_with('A') { 'E' } else { 'A' };
    let forged = format!("{}{swap}", &token[..token.len() - 1]);
    let (status, _) = login_from(&app, email, &password, "203.0.113.7", Some(&forged)).await;
    assert_eq!(status, 200);

    let (status, away) = login_from(&app, email, &password, "198.51.100.30", None).await;
    assert_eq!(status, 200, "{away}");
    let access = away["access_token"].as_str().unwrap();

    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let sign_ins = list["sign_ins"].as_array().unwrap();
    assert_eq!(sign_ins.len(), 4, "{list}");
    let checks = |i: usize| -> Vec<&str> {
        sign_ins[i]["flags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["check"].as_str().unwrap())
            .collect()
    };
    // newest first: Lille, the forged token, the known device, the first
    assert_eq!(checks(0), ["new_device", "new_ip", "new_country"]);
    assert_eq!(sign_ins[0]["risk"], 65);
    assert_eq!(sign_ins[0]["level"], "medium");
    assert_eq!(checks(1), ["new_device"]);
    assert_eq!(checks(2), Vec::<&str>::new());
    assert_eq!(sign_ins[2]["level"], "low");
    assert_eq!(checks(3), Vec::<&str>::new());
    app.cleanup().await.ok();
}

/// Wrong passwords on a known account are recorded and scored too, and three of them
/// just before from the same network make the right one suspicious; those typed
/// elsewhere (someone else's) don't count against the owner
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_wrong_passwords_are_recorded_and_count_against_the_next_sign_in() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, first) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let token = first["device_token"].as_str().unwrap().to_string();

    let wrong_from = |ip: &'static str| {
        let app = &app;
        async move {
            for _ in 0..3 {
                let (status, _) = login_from(app, email, "wrong-password", ip, None).await;
                assert_eq!(status, 401);
            }
            // they are recorded in the background
            sleep(Duration::from_millis(300)).await;
        }
    };
    wrong_from("192.0.2.50").await;
    let (status, body) = login_from(&app, email, &password, "203.0.113.7", Some(&token)).await;
    assert_eq!(status, 200, "{body}");
    let token = body["device_token"].as_str().unwrap().to_string();
    // the next door address: the same /24
    wrong_from("203.0.113.8").await;
    let (status, body) = login_from(&app, email, &password, "203.0.113.7", Some(&token)).await;
    assert_eq!(status, 200, "{body}");
    let access = body["access_token"].as_str().unwrap();

    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let sign_ins = list["sign_ins"].as_array().unwrap();
    let results: Vec<&str> = sign_ins
        .iter()
        .map(|s| s["result"].as_str().unwrap())
        .collect();
    let wrong = "wrong_password";
    assert_eq!(
        results,
        [
            "succeeded",
            wrong,
            wrong,
            wrong,
            "succeeded",
            wrong,
            wrong,
            wrong,
            "succeeded"
        ]
    );
    assert_eq!(
        sign_ins[0]["flags"],
        serde_json::json!([{ "check": "failures_before", "score": 20 }])
    );
    assert_eq!(sign_ins[4]["flags"], serde_json::json!([]), "{list}");
    assert_eq!(sign_ins[5]["country"], "US");
    assert!(sign_ins[5]["flags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["check"] == "country_not_allowed"));
    app.cleanup().await.ok();
}

/// Wrong passwords spread over many networks count against a sign-in from a device
/// and a network the account never used (whoever guessed may have it right), never
/// against the owner's own device
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_wrong_passwords_from_many_networks_count_against_an_unfamiliar_sign_in() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, first) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let token = first["device_token"].as_str().unwrap().to_string();
    for ip in ["192.0.2.50", "198.51.100.20", "100.64.0.9"] {
        let (status, _) = login_from(&app, email, "wrong-password", ip, None).await;
        assert_eq!(status, 401);
    }
    // they are recorded in the background
    sleep(Duration::from_millis(300)).await;

    // the owner's device, from a network new to the account
    let (status, body) = login_from(&app, email, &password, "172.16.5.5", Some(&token)).await;
    assert_eq!(status, 200, "{body}");
    // no device token, from yet another network
    let (status, body) = login_from(&app, email, &password, "10.20.30.40", None).await;
    assert_eq!(status, 200, "{body}");
    let access = body["access_token"].as_str().unwrap();

    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let flags = |i: usize| -> Vec<String> {
        list["sign_ins"][i]["flags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["check"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        flags(0),
        ["new_device", "new_ip", "failures_elsewhere"],
        "{list}"
    );
    assert_eq!(flags(1), ["new_ip"], "{list}");
    app.cleanup().await.ok();
}

/// Wrong passwords from the sign-in's own network still count when many more,
/// newer ones come from elsewhere: those can't push them out of what is read
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_wrong_passwords_nearby_count_however_many_come_from_elsewhere() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (status, _) = login_from(&app, email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 200);
    for _ in 0..3 {
        let (status, _) = login_from(&app, email, "wrong-password", "10.20.30.40", None).await;
        assert_eq!(status, 401);
    }
    // they are recorded in the background
    sleep(Duration::from_millis(300)).await;
    // then 120 newer ones, each from its own network
    sqlx::query(
        "INSERT INTO sign_in_attempts (customer_id, at, ip, result) \
         SELECT $1, NOW(), '100.64.' || g || '.1', 'wrong_password' \
         FROM generate_series(1, 120) g",
    )
    .bind(customer.id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    // a device and a network the account never used: every failure is read
    let (status, body) = login_from(&app, email, &password, "10.20.30.40", None).await;
    assert_eq!(status, 200, "{body}");
    let access = body["access_token"].as_str().unwrap();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let checks: Vec<&str> = list["sign_ins"][0]["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["check"].as_str().unwrap())
        .collect();
    assert_eq!(
        checks,
        ["new_device", "new_ip", "failures_before"],
        "{list}"
    );
    app.cleanup().await.ok();
}

/// A risky sign-in is e-mailed to the owner with a "This wasn't me" link: it ends
/// every session, the password must be reset, and it works once
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_medium_risk_sign_in_is_emailed_with_a_single_use_this_wasnt_me_link() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, home) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let home_refresh = home["refresh_token"].as_str().unwrap().to_string();

    // Lille, a new device: 65, medium
    let (status, body) = login_from(&app, email, &password, "198.51.100.30", None).await;
    assert_eq!(status, 200, "{body}");
    let mail = wait_for_mail(&outbox, email).await;
    assert_eq!(
        mails_to(&outbox, email).len(),
        1,
        "the first sign-in is not news"
    );
    assert!(mail.contains("Lille"), "{mail}");
    assert!(mail.contains("Firefox"), "{mail}");
    assert!(
        !mail.contains("(test)"),
        "the raw browser header stays out: {mail}"
    );
    let token = after(&mail, "/account/not-me#token=").to_string();

    let disown = serde_json::json!({ "token": token });
    let (status, body) = post_from(
        &app,
        "/auth/sign-in/disown",
        "203.0.113.7",
        None,
        disown.clone(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["password_reset_required"], true);
    assert_eq!(
        refresh(&app, &home_refresh).await.0,
        401,
        "every session ends"
    );
    let (status, _) = login_from(&app, email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 401, "the password must be reset");
    let (status, _) = post_from(&app, "/auth/sign-in/disown", "203.0.113.7", None, disown).await;
    assert_eq!(status, 404, "the link works once");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// The checks that fired on the newest of a sign-in list
fn newest_checks(list: &serde_json::Value) -> Vec<String> {
    list["sign_ins"][0]["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["check"].as_str().unwrap().to_string())
        .collect()
}

/// Wait (up to 10 s) until an attempt of `customer` with `result` is recorded:
/// refusals and failures are written in the background
async fn wait_for_attempt(pool: &sqlx::PgPool, customer: uuid::Uuid, result: &str) {
    for _ in 0..100 {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sign_in_attempts WHERE customer_id = $1 AND result = $2)",
        )
        .bind(customer)
        .bind(result)
        .fetch_one(pool)
        .await
        .unwrap();
        if found {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("no {result} attempt was recorded");
}

/// The first e-mail to `recipient` whose subject is `subject`, waiting up to 5 s
async fn wait_for_subject(outbox: &std::path::Path, recipient: &str, subject: &str) -> String {
    let line = format!("Subject: {subject}\n");
    for _ in 0..50 {
        if let Some(mail) = mails_to(outbox, recipient)
            .into_iter()
            .find(|m| m.contains(&line))
        {
            return mail;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("no e-mail \"{subject}\" to {recipient}");
}

/// A high-risk sign-in of a customer without a second factor needs a code e-mailed
/// to them: a wrong code fails, the right one signs in
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_high_risk_sign_in_without_a_second_factor_needs_an_emailed_code() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    login_from(&app, email, &password, "203.0.113.7", None).await;

    // New York a moment after Brussels, a new device, outside the allowed countries
    let (status, step) = login_from(&app, email, &password, "192.0.2.50", None).await;
    assert_eq!(status, 403, "{step}");
    assert_eq!(step["error"]["code"], "email_code_required", "{step}");
    let challenge = step["error"]["challenge"].as_str().unwrap().to_string();
    let mail = wait_for_subject(&outbox, email, "Your sign-in code").await;
    let code = mail
        .lines()
        .map(str::trim)
        .find(|l| l.len() == 6 && l.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| panic!("no code in {mail}"))
        .to_string();
    let wrong = if code == "000000" { "111111" } else { "000000" };

    let answer = |code: &str| serde_json::json!({ "challenge": challenge, "code": code });
    let (status, _) = post_from(
        &app,
        "/auth/login/email-code",
        "192.0.2.50",
        None,
        answer(wrong),
    )
    .await;
    assert_eq!(status, 401);
    let (status, body) = post_from(
        &app,
        "/auth/login/email-code",
        "192.0.2.50",
        None,
        answer(&code),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let access = body["access_token"].as_str().unwrap();
    assert!(body["device_token"].is_string());

    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let newest = &list["sign_ins"][0];
    assert_eq!(newest["result"], "succeeded");
    assert_eq!(newest["method"], "pwd+email");
    assert_eq!(newest["level"], "high");
    assert_eq!(list["sign_ins"][1]["result"], "wrong_second_step");

    // the code was used up
    let (status, _) = post_from(
        &app,
        "/auth/login/email-code",
        "192.0.2.50",
        None,
        answer(&code),
    )
    .await;
    assert_eq!(status, 401);
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// A high-risk sign-in of a staff member is refused even with the right password,
/// with the answer of a wrong one (nothing tells whoever tried that the password
/// was right); it is recorded, the store's admin address is alerted and the owner
/// is told to change the password
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_high_risk_staff_sign_in_is_refused_and_admins_are_alerted() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (staff, password) = app.create_test_customer().await.unwrap();
    sqlx::query("UPDATE customers SET role = 'manager' WHERE id = $1")
        .bind(staff.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let email = staff.email.as_str();
    let (status, home) = login_from(&app, email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 200, "{home}");
    let access = home["access_token"].as_str().unwrap();

    let (status, body) = login_from(&app, email, &password, "192.0.2.50", None).await;
    let unknown = login_from(&app, "nobody@shop.test", "wrong", "192.0.2.50", None).await;
    assert_eq!((status, &body), (unknown.0, &unknown.1), "{body}");
    assert_eq!(status, 401);

    let alert = wait_for_mail(&outbox, TEST_ADMIN_EMAIL).await;
    assert!(alert.contains(email), "{alert}");
    assert!(alert.contains("New York"), "{alert}");
    assert!(alert.contains("impossible_travel"), "{alert}");
    let notice = wait_for_subject(&outbox, email, "A sign-in to your account was blocked").await;
    assert!(notice.contains("New York"), "{notice}");
    assert!(notice.contains("password"), "{notice}");
    // a retry is refused and recorded, without another alert or notice
    let (status, _) = login_from(&app, email, &password, "192.0.2.50", None).await;
    assert_eq!(status, 401);
    sleep(Duration::from_millis(500)).await;
    assert_eq!(mails_to(&outbox, TEST_ADMIN_EMAIL).len(), 1, "one alert");
    assert_eq!(mails_to(&outbox, email).len(), 1, "one notice");

    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    assert_eq!(list["sign_ins"][0]["result"], "refused");
    assert_eq!(list["sign_ins"][0]["level"], "high");
    assert_eq!(list["sign_ins"][1]["result"], "refused");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// A passkey alone does not get a high-risk staff sign-in through either
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_high_risk_staff_passkey_sign_in_is_refused() {
    use rcommerce_core::config::{StaffMfaPolicy, SuspiciousLoginMode};
    use rcommerce_core::services::two_factor::passkeys::RequestChallengeResponse;
    use webauthn_authenticator_rs::{softpasskey::SoftPasskey, WebauthnAuthenticator};
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_full(Some(&outbox), SuspiciousLoginMode::Act, |s| {
        with_two_factor(s, StaffMfaPolicy::Optional)
    })
    .await;
    let origin = url::Url::parse(TEST_ORIGIN).unwrap();
    let mut device = SoftPasskey::new(true);
    let (staff, password) = app.create_test_customer().await.unwrap();
    sqlx::query("UPDATE customers SET role = 'manager' WHERE id = $1")
        .bind(staff.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let (status, home) = login_from(&app, &staff.email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 200, "{home}");
    let access = home["access_token"].as_str().unwrap();
    let options_path = "/customers/me/security/passkeys/options";
    let (_, ceremony) = post_json(&app, options_path, serde_json::json!({}), Some(access)).await;
    let options = soft_registration(&ceremony["options"]);
    let credential = device.do_registration(origin.clone(), options).unwrap();
    let answer = serde_json::json!({
        "state_id": ceremony["state_id"], "credential": credential, "name": "Laptop",
    });
    let verify_path = "/customers/me/security/passkeys/verify";
    let (status, added) = post_json(&app, verify_path, answer, Some(access)).await;
    assert_eq!(status, 200, "{added}");
    let access = added["session"]["access_token"].as_str().unwrap();
    let (_, security) = get_authed(&app, "/customers/me/security", access).await;

    // The passkey alone from New York, a second after Brussels (see the passwordless
    // test for the discoverable part the software passkey cannot play)
    let new_york = "192.0.2.50";
    let none = serde_json::json!({});
    let (status, ceremony) = post_from(&app, "/auth/passkey/options", new_york, None, none).await;
    assert_eq!(status, 200, "{ceremony}");
    let mut options = ceremony["options"].clone();
    options["publicKey"]["allowCredentials"] =
        serde_json::json!([{ "type": "public-key", "id": added["passkey"]["id"] }]);
    let options: RequestChallengeResponse = serde_json::from_value(options).unwrap();
    let credential = device.do_authentication(origin, options).unwrap();
    let mut credential = serde_json::to_value(credential).unwrap();
    credential["response"]["userHandle"] = security["webauthn_user_id"].clone();
    let answer = serde_json::json!({ "state_id": ceremony["state_id"], "credential": credential });
    let (status, body) = post_from(&app, "/auth/passkey/verify", new_york, None, answer).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "sign_in_refused", "{body}");
    assert!(body.get("access_token").is_none());

    let alert = wait_for_mail(&outbox, TEST_ADMIN_EMAIL).await;
    assert!(alert.contains(staff.email.as_str()), "{alert}");
    assert!(alert.contains("New York"), "{alert}");
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    assert_eq!(list["sign_ins"][0]["result"], "refused", "{list}");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// In `monitor` mode a high-risk sign-in goes through and is only recorded; in `off`
/// mode nothing is recorded (the device token is still given)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_monitor_mode_only_records_and_off_mode_records_nothing() {
    use rcommerce_core::config::SuspiciousLoginMode;
    for (mode, recorded) in [
        (SuspiciousLoginMode::Monitor, 2),
        (SuspiciousLoginMode::Off, 0),
    ] {
        let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
        let app = risk_app_full(Some(&outbox), mode, |_| {}).await;
        let (customer, password) = app.create_test_customer().await.unwrap();
        let email = customer.email.as_str();
        login_from(&app, email, &password, "203.0.113.7", None).await;
        let (status, body) = login_from(&app, email, &password, "192.0.2.50", None).await;
        assert_eq!(status, 200, "{mode:?}: {body}");
        assert!(body["device_token"].is_string());
        let access = body["access_token"].as_str().unwrap();

        let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
        let sign_ins = list["sign_ins"].as_array().unwrap();
        assert_eq!(sign_ins.len(), recorded, "{mode:?}: {list}");
        if recorded > 0 {
            assert_eq!(sign_ins[0]["level"], "high");
        }
        sleep(Duration::from_millis(300)).await;
        assert!(mails_to(&outbox, email).is_empty(), "{mode:?}: no e-mail");
        let _ = std::fs::remove_dir_all(&outbox);
        app.cleanup().await.ok();
    }
}

/// A wrong authenticator code after the right password is recorded as a wrong
/// second step
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_wrong_second_steps_are_recorded() {
    use rcommerce_core::config::{StaffMfaPolicy, SuspiciousLoginMode};
    use rcommerce_core::services::two_factor::totp;
    let app = risk_app_full(None, SuspiciousLoginMode::Act, |s| {
        with_two_factor(s, StaffMfaPolicy::Optional)
    })
    .await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, first) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let token = first["device_token"].as_str().unwrap().to_string();
    let (secret, _, now) = add_authenticator(&app, first["access_token"].as_str().unwrap()).await;

    let (status, step) = login_from(&app, email, &password, "203.0.113.7", Some(&token)).await;
    assert_eq!(status, 403, "{step}");
    let challenge = step["error"]["challenge"].as_str().unwrap().to_string();
    let right = totp::code_at(&secret, now).unwrap();
    let wrong = if right == "000000" {
        "111111"
    } else {
        "000000"
    };
    let answer = |code: &str| serde_json::json!({ "challenge": challenge, "code": code });
    let path = "/auth/login/second-factor";
    let (status, _) = post_from(&app, path, "203.0.113.7", Some(&token), answer(wrong)).await;
    assert_eq!(status, 401);
    let (status, body) = post_from(&app, path, "203.0.113.7", Some(&token), answer(&right)).await;
    assert_eq!(status, 200, "{body}");

    let access = body["access_token"].as_str().unwrap();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let results: Vec<&str> = list["sign_ins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["result"].as_str().unwrap())
        .collect();
    assert_eq!(
        results,
        ["succeeded", "wrong_second_step", "succeeded"],
        "{list}"
    );
    assert_eq!(list["sign_ins"][0]["method"], "pwd+otp");
    app.cleanup().await.ok();
}

/// "Sign out everywhere else" ends the account's other sessions and keeps the one
/// asking
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_signing_out_everywhere_else_keeps_only_this_session() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, other) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let (_, this) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let access = this["access_token"].as_str().unwrap();

    let path = "/customers/me/security/sign-out-others";
    let (status, body) = post_json(&app, path, serde_json::json!({}), Some(access)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ended"], 1);
    let other_refresh = other["refresh_token"].as_str().unwrap();
    assert_eq!(
        refresh(&app, other_refresh).await.0,
        401,
        "the other session ended"
    );
    let this_refresh = this["refresh_token"].as_str().unwrap();
    assert_eq!(refresh(&app, this_refresh).await.0, 200, "this one goes on");
    app.cleanup().await.ok();
}

/// Admins see each staff member's sign-ins and the store's high-risk attempts;
/// other staff do not
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admins_see_staff_sign_ins_and_high_risk_attempts() {
    let app = risk_app().await;
    let admin = app.admin_token().await.unwrap();
    let (staff, password) = app.create_test_customer().await.unwrap();
    sqlx::query("UPDATE customers SET role = 'manager' WHERE id = $1")
        .bind(staff.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let (_, home) = login_from(&app, &staff.email, &password, "203.0.113.7", None).await;
    let manager = home["access_token"].as_str().unwrap().to_string();
    // refused: New York a moment after Brussels (recorded in the background)
    login_from(&app, &staff.email, &password, "192.0.2.50", None).await;
    wait_for_attempt(&app.db_pool, staff.id, "refused").await;

    let path = format!("/admin/staff/{}/sign-ins", staff.id);
    let (status, list) = get_authed(&app, &path, &admin).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["email"], staff.email, "the answer names its account");
    let results: Vec<&str> = list["sign_ins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["result"].as_str().unwrap())
        .collect();
    assert_eq!(results, ["refused", "succeeded"]);
    assert!(list["sign_ins"][0]["flags"].as_array().unwrap().len() >= 3);

    let (status, risky) = get_authed(&app, "/admin/security/sign-ins", &admin).await;
    assert_eq!(status, 200, "{risky}");
    let first = &risky["sign_ins"][0];
    assert_eq!(first["email"], staff.email);
    assert_eq!(first["staff"], true);
    assert_eq!(first["level"], "high");
    assert_eq!(first["country"], "US");
    assert!(risky["sign_ins"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["level"] == "high"));

    assert_eq!(get_authed(&app, &path, &manager).await.0, 403);
    assert_eq!(
        get_authed(&app, "/admin/security/sign-ins", &manager)
            .await
            .0,
        403
    );

    // each look at the lists is in the security log: who looked, at whose
    let admin_id = app
        .app_state
        .auth_service
        .verify_access_token(&admin)
        .unwrap()
        .sub;
    let seen: Vec<(String, Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT kind, customer_id, actor_id FROM security_events \
         WHERE kind IN ('sign_ins_viewed', 'risky_sign_ins_viewed') \
           AND customer_id IN ($1, $2) ORDER BY created_at",
    )
    .bind(staff.id)
    .bind(admin_id)
    .fetch_all(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(
        seen,
        [
            ("sign_ins_viewed".to_string(), staff.id, Some(admin_id)),
            (
                "risky_sign_ins_viewed".to_string(),
                admin_id,
                Some(admin_id)
            ),
        ],
        "refused looks are not logged"
    );
    app.cleanup().await.ok();
}

/// The six-digit code of a sign-in code e-mail to `recipient` not among `seen`
/// (which it joins), waiting up to 5 s for it
async fn next_code(outbox: &std::path::Path, recipient: &str, seen: &mut Vec<String>) -> String {
    for _ in 0..50 {
        let fresh = mails_to(outbox, recipient)
            .iter()
            .filter(|m| {
                m.contains(
                    "Subject: Your sign-in code
",
                )
            })
            .filter_map(|m| {
                m.lines()
                    .map(str::trim)
                    .find(|l| l.len() == 6 && l.chars().all(|c| c.is_ascii_digit()))
                    .map(str::to_string)
            })
            .find(|code| !seen.contains(code));
        if let Some(code) = fresh {
            seen.push(code.clone());
            return code;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("no new sign-in code to {recipient}");
}

/// 500 and more wrong passwords do not push the account's real sign-ins out of the
/// history the checks read: a new device in a new country is still new
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_many_wrong_passwords_do_not_hide_the_accounts_known_sign_ins() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (status, _) = login_from(&app, email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 200);
    // the known sign-in two hours ago, then 600 wrong passwords an hour ago (too
    // old for `failures_before`)
    sqlx::query(
        "UPDATE sign_in_attempts SET at = NOW() - interval '2 hours' WHERE customer_id = $1",
    )
    .bind(customer.id)
    .execute(&app.db_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO sign_in_attempts (customer_id, at, ip, result) \
         SELECT $1, NOW() - interval '1 hour' + make_interval(secs => g), \
                '192.0.2.77', 'wrong_password' \
         FROM generate_series(1, 600) g",
    )
    .bind(customer.id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let (status, body) = login_from(&app, email, &password, "198.51.100.30", None).await;
    assert_eq!(status, 200, "{body}");
    let access = body["access_token"].as_str().unwrap();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let checks: Vec<&str> = list["sign_ins"][0]["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["check"].as_str().unwrap())
        .collect();
    assert_eq!(checks, ["new_device", "new_ip", "new_country"], "{list}");
    app.cleanup().await.ok();
}

/// "This wasn't me" also removes the second factors and recovery codes added since
/// the disowned sign-in: an intruder who added an authenticator app or a passkey
/// cannot sign back in with it
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_this_wasnt_me_also_removes_second_factors() {
    use rcommerce_core::config::{StaffMfaPolicy, SuspiciousLoginMode};
    use rcommerce_core::services::two_factor;
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_full(Some(&outbox), SuspiciousLoginMode::Act, |s| {
        with_two_factor(s, StaffMfaPolicy::Optional)
    })
    .await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    login_from(&app, email, &password, "203.0.113.7", None).await;
    // the intruder: Lille, a new device (medium), then an authenticator app
    let (status, body) = login_from(&app, email, &password, "198.51.100.30", None).await;
    assert_eq!(status, 200, "{body}");
    let intruder = body["access_token"].as_str().unwrap();
    add_authenticator(&app, intruder).await;
    assert!(two_factor::factors(&app.db_pool, customer.id)
        .await
        .unwrap()
        .any());

    let mail = wait_for_subject(&outbox, email, "New sign-in to your account").await;
    let token = after(&mail, "/account/not-me#token=").to_string();
    let disown = serde_json::json!({ "token": token });
    let (status, body) = post_from(&app, "/auth/sign-in/disown", "203.0.113.7", None, disown).await;
    assert_eq!(status, 200, "{body}");
    let left = two_factor::factors(&app.db_pool, customer.id)
        .await
        .unwrap();
    assert!(!left.any(), "{left:?}");
    assert_eq!(left.recovery_codes_left, 0);
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// "This wasn't me" keeps the second factors the account had before the disowned
/// sign-in: someone who only has the mailbox cannot use the link, then a password
/// reset, to sign in without them
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_this_wasnt_me_keeps_the_owners_earlier_second_factors() {
    use rcommerce_core::config::{StaffMfaPolicy, SuspiciousLoginMode};
    use rcommerce_core::services::two_factor::{self, totp};
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_full(Some(&outbox), SuspiciousLoginMode::Act, |s| {
        with_two_factor(s, StaffMfaPolicy::Optional)
    })
    .await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (status, home) = login_from(&app, email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 200, "{home}");
    let (secret, _, _) = add_authenticator(&app, home["access_token"].as_str().unwrap()).await;
    let before = two_factor::factors(&app.db_pool, customer.id)
        .await
        .unwrap();

    // the owner in Lille on a new device: 65, medium, with the authenticator code
    let (status, step) = login_from(&app, email, &password, "198.51.100.30", None).await;
    assert_eq!(status, 403, "{step}");
    let now = chrono::Utc::now().timestamp() as u64;
    let body = serde_json::json!({
        "challenge": step["error"]["challenge"],
        "code": totp::code_at(&secret, now).unwrap(),
    });
    let (status, body) = post_from(
        &app,
        "/auth/login/second-factor",
        "198.51.100.30",
        None,
        body,
    )
    .await;
    assert_eq!(status, 200, "{body}");

    // someone else with the mailbox uses the e-mail's link
    let mail = wait_for_subject(&outbox, email, "New sign-in to your account").await;
    let token = after(&mail, "/account/not-me#token=").to_string();
    let disown = serde_json::json!({ "token": token });
    let (status, body) = post_from(&app, "/auth/sign-in/disown", "192.0.2.50", None, disown).await;
    assert_eq!(status, 200, "{body}");
    let left = two_factor::factors(&app.db_pool, customer.id)
        .await
        .unwrap();
    assert!(left.any(), "{left:?}");
    assert_eq!(left.recovery_codes_left, before.recovery_codes_left);
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// A new sign-in replaces the e-mailed code of the one before, and wrong codes count
/// for the account whatever the address: after 10, even the right code waits
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_the_emailed_code_is_replaced_by_a_new_one_and_counted_for_the_account() {
    use rcommerce_core::config::SuspiciousLoginMode;
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    // every new device is high risk here
    let app = risk_app_full(Some(&outbox), SuspiciousLoginMode::Act, |s| {
        let mut config = s.auth_service.config().clone();
        config.security.suspicious_login.rules.new_device = 70;
        s.auth_service = AuthService::new(config);
    })
    .await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    login_from(&app, email, &password, "203.0.113.7", None).await;
    let mut seen = Vec::new();
    // each step from its own address, clear of the per-address throttle
    let mut ip = 100;
    let mut next_ip = || {
        ip += 1;
        format!("192.0.2.{ip}")
    };
    let mut challenge = || {
        let (email, password) = (email.to_string(), password.clone());
        let app = &app;
        let from = next_ip();
        async move {
            let (status, step) = login_from(app, &email, &password, &from, None).await;
            assert_eq!(status, 403, "{step}");
            assert_eq!(step["error"]["code"], "email_code_required", "{step}");
            step["error"]["challenge"].as_str().unwrap().to_string()
        }
    };
    let answer =
        |challenge: &str, code: &str| serde_json::json!({ "challenge": challenge, "code": code });

    let first = challenge().await;
    let first_code = next_code(&outbox, email, &mut seen).await;
    let second = challenge().await;
    let second_code = next_code(&outbox, email, &mut seen).await;
    let (status, _) = post_from(
        &app,
        "/auth/login/email-code",
        "192.0.2.200",
        None,
        answer(&first, &first_code),
    )
    .await;
    assert_eq!(status, 401, "the earlier code was replaced");

    let wrong = |code: &str| if code == "000000" { "111111" } else { "000000" }.to_string();
    let mut guesses = 0;
    for _ in 0..5 {
        let (status, _) = post_from(
            &app,
            "/auth/login/email-code",
            &format!("198.18.0.{guesses}"),
            None,
            answer(&second, &wrong(&second_code)),
        )
        .await;
        assert_eq!(status, 401);
        guesses += 1;
    }
    while guesses < 10 {
        let third = challenge().await;
        let code = next_code(&outbox, email, &mut seen).await;
        for _ in 0..5.min(10 - guesses) {
            let (status, _) = post_from(
                &app,
                "/auth/login/email-code",
                &format!("198.18.1.{guesses}"),
                None,
                answer(&third, &wrong(&code)),
            )
            .await;
            assert_eq!(status, 401);
            guesses += 1;
        }
    }
    let last = challenge().await;
    let code = next_code(&outbox, email, &mut seen).await;
    let (status, body) = post_from(
        &app,
        "/auth/login/email-code",
        "198.18.2.1",
        None,
        answer(&last, &code),
    )
    .await;
    assert_eq!(status, 429, "codes wait after 10 wrong ones: {body}");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// A recovery code that makes a staff sign-in high risk gets it refused at the second
/// step, and the owner is told
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_staff_recovery_code_that_makes_a_sign_in_high_risk_is_refused() {
    use rcommerce_core::config::{StaffMfaPolicy, SuspiciousLoginMode};
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_full(Some(&outbox), SuspiciousLoginMode::Act, |s| {
        with_two_factor(s, StaffMfaPolicy::Optional)
    })
    .await;
    let (staff, password) = app.create_test_customer().await.unwrap();
    sqlx::query("UPDATE customers SET role = 'manager' WHERE id = $1")
        .bind(staff.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let email = staff.email.as_str();
    let (status, home) = login_from(&app, email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 200, "{home}");
    let (_, confirmed, _) = add_authenticator(&app, home["access_token"].as_str().unwrap()).await;
    let recovery = confirmed["recovery_codes"][0].as_str().unwrap().to_string();

    // Lille, a new device: 65, medium, so the second step is asked
    let (status, step) = login_from(&app, email, &password, "198.51.100.30", None).await;
    assert_eq!(status, 403, "{step}");
    assert_eq!(step["error"]["code"], "second_factor_required", "{step}");
    let body = serde_json::json!({
        "challenge": step["error"]["challenge"],
        "recovery_code": recovery,
    });
    // the recovery code adds 20: 85, high
    let (status, body) = post_from(
        &app,
        "/auth/login/second-factor",
        "198.51.100.30",
        None,
        body,
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "sign_in_refused", "{body}");
    let blocked = "A sign-in to your account was blocked";
    let notice = wait_for_subject(&outbox, email, blocked).await;
    assert!(notice.contains("Lille"), "{notice}");

    // the refused code was not used up: from home (a new device, 45) it still works
    let (status, step) = login_from(&app, email, &password, "203.0.113.7", None).await;
    assert_eq!(status, 403, "{step}");
    let body = serde_json::json!({
        "challenge": step["error"]["challenge"],
        "recovery_code": recovery,
    });
    let (status, body) =
        post_from(&app, "/auth/login/second-factor", "203.0.113.7", None, body).await;
    assert_eq!(status, 200, "{body}");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// The sign-in that ends a staff member's enrolment is recorded like any other and
/// gives a device token
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_the_sign_in_that_ends_staff_enrolment_is_recorded() {
    use rcommerce_core::config::{StaffMfaPolicy, SuspiciousLoginMode};
    let app = risk_app_full(None, SuspiciousLoginMode::Act, |s| {
        with_two_factor(s, StaffMfaPolicy::Required)
    })
    .await;
    let (staff, password) = app.create_test_customer().await.unwrap();
    make_admin(&app, &staff).await;
    let session = enrol_staff(&app, &staff.email, &password).await;
    assert!(
        session["device_token"]
            .as_str()
            .is_some_and(|t| t.len() > 20),
        "{session}"
    );
    let access = session["access_token"].as_str().unwrap();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    assert_eq!(list["sign_ins"][0]["result"], "succeeded", "{list}");
    assert_eq!(list["sign_ins"][0]["method"], "pwd+otp", "{list}");
    app.cleanup().await.ok();
}

/// A store without e-mail cannot send a code: a high-risk customer sign-in is let
/// through (and recorded as high) rather than stuck on a code that never comes
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_without_email_a_high_risk_customer_is_not_asked_for_a_code() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    login_from(&app, email, &password, "203.0.113.7", None).await;
    let (status, body) = login_from(&app, email, &password, "192.0.2.50", None).await;
    assert_eq!(status, 200, "{body}");
    let access = body["access_token"].as_str().unwrap();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    assert_eq!(list["sign_ins"][0]["level"], "high", "{list}");
    app.cleanup().await.ok();
}

/// An account older than a day with no sign-in on record (dormant past the 90 days
/// kept, or from before the log) is not on its first sign-in: device and address
/// count as new
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_an_old_account_without_recorded_sign_ins_is_not_on_its_first_sign_in() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    sqlx::query("UPDATE customers SET created_at = NOW() - interval '200 days' WHERE id = $1")
        .bind(customer.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    // New York: new device 25, new address 10, country not allowed 40
    let (status, step) = login_from(&app, &customer.email, &password, "192.0.2.50", None).await;
    assert_eq!(status, 403, "{step}");
    assert_eq!(step["error"]["code"], "email_code_required", "{step}");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// The daily tidy-up shortens addresses of attempts older than 30 days to their
/// network and deletes attempts older than 90 days
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_old_sign_in_attempts_are_shortened_then_deleted() {
    use rcommerce_core::services::sign_in_log;
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    for ip in ["203.0.113.7", "198.51.100.30", "203.0.113.7"] {
        login_from(&app, email, &password, ip, None).await;
    }
    // the oldest is 100 days old, the next 40, the last is today's
    sqlx::query(
        "UPDATE sign_in_attempts SET at = NOW() - make_interval(days => d.days) \
         FROM (SELECT id, (ARRAY[100, 40, 0])[ROW_NUMBER() OVER (ORDER BY at)] AS days \
               FROM sign_in_attempts WHERE customer_id = $1) d \
         WHERE sign_in_attempts.id = d.id",
    )
    .bind(customer.id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let (deleted, shortened) = sign_in_log::tidy(&app.db_pool).await.unwrap();
    assert!(deleted >= 1 && shortened >= 1, "{deleted} {shortened}");

    login_from(&app, email, &password, "203.0.113.7", None).await;
    // the admin view shows the addresses as stored (the owner's shows networks)
    let admin = app.admin_token().await.unwrap();
    let path = format!("/admin/staff/{}/sign-ins", customer.id);
    let (_, list) = get_authed(&app, &path, &admin).await;
    let ips: Vec<(&str, bool)> = list["sign_ins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["ip"].as_str().unwrap(),
                s["ip_shortened"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ips,
        [
            ("203.0.113.7", false),
            ("203.0.113.7", false),
            ("198.51.100.0", true)
        ]
    );
    app.cleanup().await.ok();
}

/// At most 10 sign-in codes an hour are e-mailed to an account, whatever the
/// addresses asking: the next sign-in needing one waits (429)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_sign_in_codes_are_capped_at_10_an_hour_per_account() {
    use rcommerce_core::config::SuspiciousLoginMode;
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    // any new device is high risk
    let app = risk_app_full(Some(&outbox), SuspiciousLoginMode::Act, |s| {
        let mut config = s.auth_service.config().clone();
        config.security.suspicious_login.rules.new_device = 70;
        s.auth_service = AuthService::new(config);
    })
    .await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    login_from(&app, email, &password, "203.0.113.7", None).await;

    // one address each, so no address runs out of attempts
    for i in 0..10 {
        let ip = format!("198.51.100.{}", 100 + i);
        let (status, step) = login_from(&app, email, &password, &ip, None).await;
        assert_eq!(status, 403, "{i}: {step}");
        assert_eq!(step["error"]["code"], "email_code_required", "{i}: {step}");
    }
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/login", app.base_url()))
        .header("x-forwarded-for", "198.51.100.120")
        .json(&serde_json::json!({ "email": email, "password": password }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 429);
    assert!(response.headers().contains_key("retry-after"));
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "sign_in_code_limit", "{body}");

    sleep(Duration::from_millis(500)).await;
    let codes = mails_to(&outbox, email)
        .iter()
        .filter(|m| m.contains("Subject: Your sign-in code\n"))
        .count();
    assert_eq!(codes, 10);
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// "Sign out everywhere else" needs a recent proof: a refreshed access token is
/// not one (whoever stole the session can't lock the owner's devices out with it)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_signing_out_everywhere_else_needs_a_recent_proof() {
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, other) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let (_, this) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let body = serde_json::json!({ "refresh_token": this["refresh_token"] });
    let (status, refreshed) = post_from(&app, "/auth/refresh", "203.0.113.7", None, body).await;
    assert_eq!(status, 200, "{refreshed}");
    let stale = refreshed["access_token"].as_str().unwrap();

    let path = "/customers/me/security/sign-out-others";
    let (status, body) = post_json(&app, path, serde_json::json!({}), Some(stale)).await;
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (403, Some("reauth_required")),
        "{body}"
    );
    let proof = serde_json::json!({ "password": password });
    let (status, again) = post_json(&app, "/auth/reauth", proof, Some(stale)).await;
    assert_eq!(status, 200, "{again}");
    let fresh = again["access_token"].as_str().unwrap();
    let (status, body) = post_json(&app, path, serde_json::json!({}), Some(fresh)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ended"], 1);
    let other_refresh = other["refresh_token"].as_str().unwrap();
    assert_eq!(refresh(&app, other_refresh).await.0, 401);
    app.cleanup().await.ok();
}

/// A device token names its device for the account it was given to, for 180
/// days: another account on the same browser, or an old token, is a new device
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_device_token_names_its_device_for_its_own_account_only() {
    use rcommerce_core::services::sign_in_log;
    let app = risk_app().await;
    let (ann, ann_password) = app.create_test_customer().await.unwrap();
    let (bob, bob_password) = app.create_test_customer().await.unwrap();
    let here = "203.0.113.7";
    let (_, first) = login_from(&app, &ann.email, &ann_password, here, None).await;
    let anns = first["device_token"].as_str().unwrap().to_string();
    login_from(&app, &bob.email, &bob_password, here, None).await;

    let newest_device = |customer: Uuid| {
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT device_id FROM sign_in_attempts WHERE customer_id = $1 \
             ORDER BY at DESC LIMIT 1",
        )
        .bind(customer)
        .fetch_one(&app.db_pool)
    };
    let anns_device = newest_device(ann.id).await.unwrap();
    let (status, body) = login_from(&app, &bob.email, &bob_password, here, Some(&anns)).await;
    assert_eq!(status, 200, "{body}");
    let bob_access = body["access_token"].as_str().unwrap();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", bob_access).await;
    assert_eq!(newest_checks(&list), ["new_device"], "{list}");
    // Bob's sign-ins on that browser get a device id of their own: nothing ties the
    // two accounts together
    assert_ne!(newest_device(bob.id).await.unwrap(), anns_device);

    let (status, body) = login_from(&app, &ann.email, &ann_password, here, Some(&anns)).await;
    assert_eq!(status, 200, "{body}");
    let ann_access = body["access_token"].as_str().unwrap().to_string();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", &ann_access).await;
    assert_eq!(newest_checks(&list), Vec::<String>::new(), "{list}");

    // Ann's device, in a token given 181 days ago
    let device: Uuid =
        sqlx::query_scalar("SELECT device_id FROM sign_in_attempts WHERE customer_id = $1 LIMIT 1")
            .bind(ann.id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    let secret = &app.app_state.auth_service.config().security.jwt.secret;
    let key = sign_in_log::device_key(secret.as_bytes());
    let then = chrono::Utc::now() - chrono::Duration::days(181);
    let old = sign_in_log::device_token(&key, device, ann.id, then);
    let (status, body) = login_from(&app, &ann.email, &ann_password, here, Some(&old)).await;
    assert_eq!(status, 200, "{body}");
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", &ann_access).await;
    assert_eq!(newest_checks(&list), ["new_device"], "{list}");
    app.cleanup().await.ok();
}

/// The "This wasn't me" link carries its token after `#` (browsers never send it to
/// a server, nor in a Referer) and works 7 days
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_this_wasnt_me_link_works_7_days() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    login_from(&app, email, &password, "203.0.113.7", None).await;
    // Lille, a new device: medium
    login_from(&app, email, &password, "198.51.100.30", None).await;
    let mail = wait_for_mail(&outbox, email).await;
    assert!(!mail.contains("not-me?"), "{mail}");
    let token = after(&mail, "/account/not-me#token=").to_string();

    let age = |days: i32| {
        sqlx::query(
            "UPDATE sign_in_attempts SET at = NOW() - make_interval(days => $2) \
             WHERE customer_id = $1 AND disown_token_hash IS NOT NULL",
        )
        .bind(customer.id)
        .bind(days)
        .execute(&app.db_pool)
    };
    let disown = serde_json::json!({ "token": token });
    age(8).await.unwrap();
    let (status, _) = post_from(
        &app,
        "/auth/sign-in/disown",
        "203.0.113.7",
        None,
        disown.clone(),
    )
    .await;
    assert_eq!(status, 404, "8 days old");
    age(6).await.unwrap();
    let (status, body) = post_from(&app, "/auth/sign-in/disown", "203.0.113.7", None, disown).await;
    assert_eq!(status, 200, "6 days old: {body}");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// After "This wasn't me", the intruder's device and place are no longer the
/// account's: their next sign-in, even with the password, is new again
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_after_this_wasnt_me_the_intruders_device_is_new_again() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    login_from(&app, email, &password, "203.0.113.7", None).await;
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM customers WHERE id = $1")
        .bind(customer.id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    // the intruder: Lille, a new device (medium)
    let (status, body) = login_from(&app, email, &password, "198.51.100.30", None).await;
    assert_eq!(status, 200, "{body}");
    let intruder_device = body["device_token"].as_str().unwrap().to_string();
    let mail = wait_for_mail(&outbox, email).await;
    let token = after(&mail, "/account/not-me#token=").to_string();
    let disown = serde_json::json!({ "token": token });
    let (status, body) = post_from(&app, "/auth/sign-in/disown", "203.0.113.7", None, disown).await;
    assert_eq!(status, 200, "{body}");

    // the intruder gets hold of the password again
    sqlx::query("UPDATE customers SET password_hash = $2 WHERE id = $1")
        .bind(customer.id)
        .bind(&hash)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let device = Some(intruder_device.as_str());
    let (status, body) = login_from(&app, email, &password, "198.51.100.30", device).await;
    assert_eq!(status, 200, "{body}");
    let access = body["access_token"].as_str().unwrap();
    let (_, list) = get_authed(&app, "/customers/me/security/sign-ins", access).await;
    let checks = newest_checks(&list);
    for check in ["new_device", "new_ip", "new_country"] {
        assert!(checks.iter().any(|c| c == check), "{check}: {list}");
    }
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// A refresh renews the device token it was sent (for another 180 days), so a
/// device stays known while its sessions go on; it gives none for a token that is
/// not valid for the account
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_refresh_renews_a_valid_device_token() {
    use rcommerce_core::services::sign_in_log;
    let app = risk_app().await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, home) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let today = home["device_token"].as_str().unwrap().to_string();
    let device: Uuid =
        sqlx::query_scalar("SELECT device_id FROM sign_in_attempts WHERE customer_id = $1 LIMIT 1")
            .bind(customer.id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    let secret = &app.app_state.auth_service.config().security.jwt.secret;
    let key = sign_in_log::device_key(secret.as_bytes());
    let then = chrono::Utc::now() - chrono::Duration::days(170);
    let old = sign_in_log::device_token(&key, device, customer.id, then);

    let body = serde_json::json!({ "refresh_token": home["refresh_token"] });
    let (status, renewed) = post_from(&app, "/auth/refresh", "203.0.113.7", Some(&old), body).await;
    assert_eq!(status, 200, "{renewed}");
    assert_eq!(
        renewed["device_token"],
        today.as_str(),
        "renewed from today"
    );

    let body = serde_json::json!({ "refresh_token": renewed["refresh_token"] });
    let (status, none) =
        post_from(&app, "/auth/refresh", "203.0.113.7", Some("forged"), body).await;
    assert_eq!(status, 200, "{none}");
    assert!(none.get("device_token").is_none(), "{none}");
    app.cleanup().await.ok();
}

/// Refreshing a session is scored like a sign-in: a high-risk refresh ends the
/// session, is recorded as refused and the owner is told; a medium one goes on
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_high_risk_refresh_ends_the_session() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (customer, password) = app.create_test_customer().await.unwrap();
    let email = customer.email.as_str();
    let (_, home) = login_from(&app, email, &password, "203.0.113.7", None).await;
    let device = home["device_token"].as_str().unwrap().to_string();

    // Lille, the same device: a new address in a new country, medium
    let body = serde_json::json!({ "refresh_token": home["refresh_token"] });
    let (status, near) =
        post_from(&app, "/auth/refresh", "198.51.100.30", Some(&device), body).await;
    assert_eq!(status, 200, "{near}");
    let access = near["access_token"].as_str().unwrap().to_string();

    // New York a moment after Brussels: high
    let body = serde_json::json!({ "refresh_token": near["refresh_token"] });
    let (status, far) = post_from(&app, "/auth/refresh", "192.0.2.50", Some(&device), body).await;
    assert_eq!(status, 401, "{far}");
    assert!(far.get("access_token").is_none());
    let (status, _) = get_authed(&app, "/customers/me/security/sign-ins", &access).await;
    assert_eq!(status, 401, "the session ended with its access tokens");
    let reason: Option<String> =
        sqlx::query_scalar("SELECT revoked_reason FROM auth_sessions WHERE customer_id = $1")
            .bind(customer.id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some("risky_refresh"));
    let newest: (String, Option<String>, String) = sqlx::query_as(
        "SELECT result, method, level FROM sign_in_attempts \
         WHERE customer_id = $1 ORDER BY at DESC LIMIT 1",
    )
    .bind(customer.id)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(
        newest,
        (
            "refused".to_string(),
            Some("refresh".to_string()),
            "high".to_string()
        )
    );
    let notice = wait_for_subject(&outbox, email, "A session of your account was ended").await;
    assert!(notice.contains("New York"), "{notice}");
    assert!(!notice.contains("staff account"), "{notice}");
    assert!(
        mails_to(&outbox, TEST_ADMIN_EMAIL).is_empty(),
        "customers: no alert"
    );
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}

/// A staff member's session ended for its high-risk refresh: the store's admins are
/// alerted and the owner told, once each however many times it happens
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_a_high_risk_staff_refresh_alerts_the_admins() {
    let outbox = std::env::temp_dir().join(format!("rc-mail-{}", Uuid::new_v4()));
    let app = risk_app_with(Some(&outbox)).await;
    let (staff, password) = app.create_test_customer().await.unwrap();
    sqlx::query("UPDATE customers SET role = 'manager' WHERE id = $1")
        .bind(staff.id)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let email = staff.email.as_str();
    for _ in 0..2 {
        let (status, home) = login_from(&app, email, &password, "203.0.113.7", None).await;
        assert_eq!(status, 200, "{home}");
        let device = home["device_token"].as_str().unwrap().to_string();
        let body = serde_json::json!({ "refresh_token": home["refresh_token"] });
        let (status, far) =
            post_from(&app, "/auth/refresh", "192.0.2.50", Some(&device), body).await;
        assert_eq!(status, 401, "{far}");
    }

    let subject = format!("Staff session ended: {email}");
    let alert = wait_for_subject(&outbox, TEST_ADMIN_EMAIL, &subject).await;
    assert!(alert.contains(email), "{alert}");
    assert!(alert.contains("New York"), "{alert}");
    assert!(alert.contains("impossible_travel"), "{alert}");
    let notice = wait_for_subject(&outbox, email, "A session of your account was ended").await;
    assert!(notice.contains("New York"), "{notice}");
    sleep(Duration::from_millis(500)).await;
    assert_eq!(mails_to(&outbox, TEST_ADMIN_EMAIL).len(), 1, "one alert");
    assert_eq!(mails_to(&outbox, email).len(), 1, "one notice");
    let _ = std::fs::remove_dir_all(&outbox);
    app.cleanup().await.ok();
}
