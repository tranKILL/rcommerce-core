# Configuration Reference

This document provides a complete reference for all configuration options in R commerce.

## Configuration File Format

R commerce uses TOML format for configuration files, with support for environment variable overrides.

## Top-Level Configuration Structure

```toml
[server]
[database]
[payment]
[shipping]
[notifications]
[logging]
[cache]
[security]
[rate_limiting]
[search]
[compatibility]
[migration]
[features]
```

## Server Configuration

```toml
[server]
# HTTP server settings
host = "0.0.0.0"           # Bind address (0.0.0.0 for all interfaces)
port = 8080                # HTTP port
graceful_shutdown_timeout = "30s"  # How long to wait for connections to close

# Request settings
max_request_size = "10MB"  # Maximum request body size
keep_alive = true          # Enable HTTP keep-alive
keep_alive_timeout = "75s" # Keep-alive timeout

# Worker threads (0 = automatic based on CPU count)
worker_threads = 0

# Rate limiting (per IP)
rate_limit_per_minute = 1000
rate_limit_burst = 200

# CORS settings
[cors]
enabled = true
allowed_origins = ["*"]    # or specific origins: ["https://store.com"]
allowed_methods = ["GET", "POST", "PUT", "PATCH", "DELETE"]
allowed_headers = ["Content-Type", "Authorization", "X-Requested-With", "X-Device-Token"]
expose_headers = ["X-Request-ID", "X-Rate-Limit-Remaining"]
allow_credentials = true
max_age = "1h"
```

**Environment Variables:**
```bash
RCOMMERCE_SERVER_HOST=0.0.0.0
RCOMMERCE_SERVER_PORT=3000
RCOMMERCE_SERVER_WORKER_THREADS=4
RCOMMERCE_SERVER_RATE_LIMIT_PER_MINUTE=5000
```

## Database Configuration

### PostgreSQL Configuration

```toml
[database]
type = "postgres"          # Database type: "postgres"

# Connection settings
host = "localhost"
port = 5432
username = "rcommerce"
password = "secure_password"
database = "rcommerce_prod"

# Connection pooling
pool_size = 20             # Maximum connections in pool
max_lifetime = "30min"     # Maximum lifetime of a connection
idle_timeout = "10min"     # Idle timeout before closing connection
connection_timeout = "30s" # Timeout for new connection

# SSL/TLS settings (PostgreSQL)
ssl_mode = "prefer"        # Options: "disable", "prefer", "require"
ssl_cert = "/path/to/client-cert.pem"    # Optional
ssl_key = "/path/to/client-key.pem"      # Optional
ssl_root_cert = "/path/to/ca-cert.pem"   # Optional

# Connection URI (alternative to individual fields)
# url = "postgres://user:pass@host:5432/database?sslmode=require"

# Schema (PostgreSQL)
schema = "public"

# Application name (PostgreSQL)
application_name = "rcommerce"
```


page_size = "4096"         # Page size in bytes

temp_store = "MEMORY"      # Temp store: "MEMORY", "FILE"
```

**Environment Variables:**
```bash
RCOMMERCE_DATABASE_TYPE=postgres
RCOMMERCE_DATABASE_HOST=prod-db.example.com
RCOMMERCE_DATABASE_USERNAME=rcommerce
RCOMMERCE_DATABASE_PASSWORD=secure_password
RCOMMERCE_DATABASE_POOL_SIZE=50
```

## Rate Limiting and Client IP Configuration

```toml
[rate_limiting]
enabled = true
requests_per_minute = 60
trusted_proxies = ["127.0.0.1/32", "::1/128"]
max_forwarded_hops = 8
max_tracked_ips = 50000
login_ip_max_attempts = 30
login_pair_max_failures = 10
login_window_secs = 900
```

`trusted_proxies` contains CIDRs for actual reverse-proxy peers; invalid CIDRs
prevent startup. Forwarding headers from any other peer are ignored. For a
trusted peer, `X-Forwarded-For` is processed right-to-left past trusted proxy
addresses. The socket peer comes from Axum `ConnectInfo`, and the resolved
address is used by the request limiter, login throttles, and API-key audit
trail. Malformed or overlong chains from a trusted proxy are rejected.

The login limits use bounded, per-process maps: one budget counts every attempt
from a source IP, and the other counts failures for a source-IP/canonical-email
pair. A successful login clears only that pair. Exceeding either budget returns
`429` with `Retry-After`. See the reverse-proxy guide for the required
Cloudflare → Caddy → Axum configuration.

## Payment Configuration

```toml
[payment]
default_gateway = "stripe"  # checkout: "stripe", "airwallex", or test-only "mock"
test_mode = false           # production

[payment.stripe]
enabled = true
secret_key = "sk_live_your_secret_key_here"
publishable_key = "pk_live_your_publishable_key_here"
webhook_secret = "whsec_your_webhook_secret_here"

[payment.airwallex]
enabled = false
client_id = "your_client_id"
api_key = "your_api_key"
webhook_secret = "your_webhook_secret"
demo = false
```

The mock gateway is registered only when `payment.test_mode = true`. Checkout
accepts only `mock`, `stripe`, or `airwallex` as its default gateway. The
selected real gateway must be enabled and have its required credentials;
startup fails for an unsupported, disabled, or incomplete selection and never
falls back to another gateway. Production must use `test_mode = false`.

**Environment Variables:**
```bash
STRIPE_API_KEY=sk_live_xxx
STRIPE_WEBHOOK_SECRET=whsec_xxx
AIRWALLEX_CLIENT_ID=your_client_id
AIRWALLEX_API_KEY=your_api_key
AIRWALLEX_WEBHOOK_SECRET=your_webhook_secret
```

## Shipping Configuration

```toml
[shipping]
# Default shipping provider
default_provider = "shipstation"

# Calculation settings
default_weight_unit = "lb"      # "lb", "oz", "kg", "g", "lb"
default_dimension_unit = "in"   # "in", "cm", "mm"

# Shipping zones
[[shipping.zones]]
name = "Domestic US"
countries = ["US"]
default_service = "ground"

[[shipping.zones]]
name = "International"
countries = ["CA", "MX", "GB", "DE", "FR", "AU", "JP"]
default_service = "standard"

# Free shipping rule
[shipping.free_shipping]
enabled = true
min_order_value = 75.00           # Free shipping on orders $75+
countries = ["US", "CA"]

# ShipStation Configuration
[shipping.shipstation]
enabled = true
api_key = "your_api_key"
api_secret = "your_api_secret"
webhook_secret = "your_webhook_secret"

# EasyPost Configuration
[shipping.easypost]
enabled = false
api_key = "your_api_key"

# Dianxiaomi Configuration (Chinese market)
[shipping.dianxiaomi]
enabled = false
app_key = "your_app_key"
app_secret = "your_app_secret"
base_url = "https://erp.dianxiaomi.com"
```

## Notification Configuration

```toml
[carts]                        # cart retention
delete_inactive_after_months = 6  # daily: carts unchanged that long are deleted with their lines; unset keeps all
reminder_after_hours = [4, 48]    # cart reminders (docs/api/17-cart-reminders.md); empty or unset: none
reminder_min_subtotal = "20.00"   # carts below this subtotal (excl. VAT) get no reminder

[push]                         # push notifications to the mobile apps (docs/api/18-push-notifications.md)
provider = "fcm"               # "fcm", "log" (development: logged only); unset: no push
fcm_project_id = "my-store"    # the Firebase project
fcm_credentials_file = "/run/secrets/firebase.json"  # its service account key (JSON)

[link_check]                   # outside links of products, articles and footers (docs/api/22-product-links.md)
enabled = false                # true: check them every hour (outside requests); off by default
batch = 200                    # addresses checked per run

[invoicing]                    # legal invoices (docs/architecture/peppol.md)
enabled = false
number_prefix = "F"            # F2026-00001
credit_note_prefix = "NC"      # NC2026-00001
payment_terms_days = 30
[invoicing.seller]             # name, vat_number, company_number, street, city, postcode, country, iban, bic, email

[peppol]                       # Peppol e-invoicing of invoices to companies
enabled = false
provider = "peppyrus"          # scrada, einvoicebe, falco, acube, b2brouter, iopole, superpdp, simulated
production = false
api_key = "env:PEPPOL_API_KEY"
poll_minutes = 15

[notifications]
# Email sender
from_name = "Your Store"
from_email = "orders@yourstore.com"

# E-mail languages (see docs/architecture/10-notifications.md)
default_locale = "en"          # when no request, customer or order names one
locales_dir = "/etc/rcommerce/email-locales"   # optional: <locale>.toml catalogues

# Queue settings
queue_size = 1000              # Maximum queued notifications
worker_count = 2               # Number of worker threads
retry_attempts = 3             # Retry failed notifications
retry_delay_seconds = 300      # 5 minutes between retries

[notifications.email]
provider = "smtp"              # or "sendgrid", "ses", "mailgun"
template_dir = "/etc/rcommerce/templates/email"

# SMTP Configuration
[notifications.email.smtp]
host = "smtp.sendgrid.net"
port = 587
username = "apikey"
password = "SG.your_api_key"
from_address = "orders@yourstore.com"
use_tls = true

# SendGrid API Configuration (alternative to SMTP)
[notifications.email.sendgrid]
api_key = "SG.your_api_key"
from_address = "orders@yourstore.com"

# SMS Configuration
[notifications.sms]
enabled = false
provider = "twilio"            # or "aws-sms"

[notifications.sms.twilio]
account_sid = "your_account_sid"
auth_token = "your_auth_token"
from_number = "+1234567890"

# Webhook Configuration
[notifications.webhooks]
enabled = true
timeout_seconds = 30
max_concurrent = 50
retry_policy = "exponential"   # "linear" or "exponential"
```

## Logging Configuration

```toml
[logging]
# Log level: "error", "warn", "info", "debug", "trace"
level = "info"

# Log format: "json" or "text"
format = "json"

# Output destinations
[logging.outputs]
# Console output
console = { enabled = true, format = "text" }

# File output
file = {
    enabled = true,
    path = "/var/log/rcommerce/rcommerce.log",
    rotation = "daily",      # "daily", "hourly", "size"
    max_size = "100MB",      # For size-based rotation
    max_files = 10,          # Keep last N rotated files
    compress = true
}

# Syslog output (Unix systems only)
syslog = {
    enabled = false,
    facility = "local0",
    tag = "rcommerce"
}

# Performance logging
[logging.performance]
enable_slow_query_log = true
slow_query_threshold_ms = 1000
enable_http_timing = true

# Security logging
[logging.security]
log_auth_attempts = true
log_failed_auth = true
log_failed_payment = true
mask_sensitive_data = true
```

**Environment Variables:**
```bash
RCOMMERCE_LOGGING_LEVEL=debug
RCOMMERCE_LOGGING_FORMAT=json
RCOMMERCE_RUST_LOG=rcommerce=debug,sqlx=warn
```

## Cache Configuration

```toml
[cache]
# Cache provider: "redis", "memory", "none"
provider = "redis"

# In-memory cache (when provider = "memory")
[cache.memory]
max_size_mb = 100           # Maximum cache size
ttl_seconds = 300           # Default TTL

timeout_ms = 1000
user = "default"
password = "your_redis_password"
database = 0

# Connection pooling
pool_size = 10
max_lifetime = "30min"
idle_timeout = "10min"
connection_timeout = "5s"

# Key prefixes
key_prefix = "rcommerce:"

# Cache namespaces
[cache.namespaces]
products = { ttl_seconds = 3600 }       # 1 hour
orders = { ttl_seconds = 1800 }         # 30 minutes
customers = { ttl_seconds = 3600 }
sessions = { ttl_seconds = 7200 }       # 2 hours
rate_limits = { ttl_seconds = 60 }      # 1 minute

# Redis Cluster (optional)
[cache.cluster]
enabled = false
nodes = ["redis://node1:6379", "redis://node2:6379", "redis://node3:6379"]
```

## Security Configuration

```toml
[security]
# API Key settings
api_key_prefix_length = 8    # Length of prefix in API keys (for identification)
api_key_secret_length = 32   # Length of secret portion

# Rate limiting per key type
[security.rate_limits]
publishable = { requests_per_minute = 100, burst = 20 }
secret = { requests_per_minute = 1000, burst = 200 }
restricted = { requests_per_minute = 500, burst = 100 }
admin = { requests_per_minute = 5000, burst = 1000 }

# Session settings
[security.sessions]
enabled = true
ttl_hours = 24               # Session TTL
renewal_threshold = 0.8      # Renew when 80% expired
store = "cache"              # "cache" or "database"

# JWT settings (for admin sessions)
[security.jwt]
secret = "your_jwt_secret_key_here_32_chars_min"
expiry_minutes = 30
issuer = "rcommerce"
audience = "rcommerce-api"

# Password settings
[security.passwords]
min_length = 8
require_uppercase = true
require_lowercase = true
require_numbers = true
require_special_chars = true
max_age_days = 90            # Password expiry
prevent_password_reuse = 5   # Can't reuse last N passwords

# Key of the unsubscribe links in the e-mail list (see docs/api/16-marketing-consent.md);
# set it so links already sent keep working when jwt.secret changes. Unset: the JWT secret.
# It goes in [security] itself, before the [security.*] tables:
#   unsubscribe_key = "…"   # openssl rand -base64 32

# Two-step sign-in (see docs/api/14-two-factor.md)
[security.mfa]
staff = "optional"           # "required": staff get no token without a second factor
encryption_key = ""          # base64 of 32 random bytes; encrypts authenticator secrets
                             # (openssl rand -base64 32); empty = no authenticator apps
issuer = "My Store"          # name shown in authenticator apps (default: webauthn.rp_name)

# Passkeys (WebAuthn)
[security.webauthn]
rp_id = "example.com"        # registrable domain shared by the storefront and back office;
                             # unset = no passkeys
rp_name = "My Store"         # name in the browser's passkey dialogs
origins = ["https://www.example.com", "https://admin.example.com"]

# Suspicious sign-ins (see docs/api/25-suspicious-sign-ins.md)
[security.suspicious_login]
mode = "act"                 # "monitor": record and score only; "off": record nothing
geoip_path = "/var/lib/rcommerce/dbip-city-lite.mmdb"   # unset = places unknown
geoip_auto_update = true     # download DB-IP Lite City when missing or a month old
medium = 40                  # from this total the owner is e-mailed
high = 70                    # from this total: extra step (customers), refused (staff), refresh ends the session
new_device = 25              # each check's score; 0 turns the check off
new_ip = 10
new_country = 30
impossible_travel = 50
max_speed_kmh = 1000.0
country_not_allowed = 40
allowed_countries = []       # ISO codes, e.g. ["BE", "NL", "FR"]; empty = any country
countries_in_an_hour = 40
countries_per_hour = 3
failures_before = 20         # failed attempts in the 15 minutes before, same network or device
failures_elsewhere = 20      # the same from anywhere, for a device and network new to the
                             # account; raises a sign-in to medium at most
failures_count = 3
recovery_code = 20

# CORS settings (duplicate of server.cors for clarity)
[security.cors]
enabled = true
allowed_origins = ["*"]
max_age = "1h"

# Webhook security
[security.webhooks]
require_https = true         # Webhook URLs must use HTTPS
verify_signatures = true     # Verify webhook signatures
hmac_algorithm = "sha256"    # HMAC algorithm

# Allowed IP ranges (optional)
[security.ip_whitelist]
enabled = false
allowed_ranges = ["10.0.0.0/8", "172.16.0.0/12"]
```

**Environment Variables:**
```bash
RCOMMERCE_SECURITY_JWT_SECRET=your_secret_here
RCOMMERCE_SECURITY_API_KEY_SECRET_LENGTH=40
RCOMMERCE_SECURITY_WEBHOOK_VERIFY_SIGNATURES=true
```

## Search Configuration

Catalogue search (`GET /api/v1/products?q=...`). The default uses PostgreSQL
full-text search and needs no extra service. Elasticsearch is optional: it adds
typo tolerance ("perseuse" finds "perceuse"), accent-insensitive matching,
prefix matching while typing and infix matching inside compound words
("boormachine" finds "accuboormachine"), and moves search load off the
database.

```toml
[search]
# "postgres" (default) or "elasticsearch"
engine = "elasticsearch"
elasticsearch_url = "http://localhost:9200"
# elasticsearch_api_key = "base64-api-key"   # sent as "Authorization: ApiKey ..."

# Alias the API searches; each full reindex builds a new index behind it
index = "rcommerce-products"

# Languages indexed (product translations, falling back to the base text).
# The first one is used when a request asks for an unlisted language.
# fr, nl, en, de, it, es, pt, tr and ro get stemming and stop words; others
# (pl...) are folded and lowercased.
locales = ["en", "fr", "nl"]
```

How it behaves:

- The index holds searchable text, category ids and the active flag only.
  Product cards are always loaded from PostgreSQL, so prices and stock are
  never stale.
- On startup, if the alias does not exist, the index is built in the
  background. Until then, and whenever Elasticsearch fails, search falls back
  to PostgreSQL.
- Creating, updating or deleting a product or a product translation through
  the admin API re-indexes that product in the background.
- After imports or direct SQL changes, rebuild the index with
  `rcommerce search reindex`. It builds a new index and swaps the alias, so
  search keeps working while it runs.

## Several Stores

One process can serve several isolated stores, each with its own database, token secret and audience, upload directory and payment credentials, selected by host name. See [Several stores in one process](../deployment/multi-store.md).

```toml
[stores.shop-a]
hostnames = ["shop-a.example"]
role = "merchant"            # or "catalogue"

[stores.shop-a.database]
database = "rc_shop_a"

[stores.shop-a.security.jwt]
secret = "a-different-secret-of-at-least-32-bytes"
```

Related settings:

| Setting | Default | Meaning |
|---|---|---|
| `security.jwt.audience` | `rcommerce-api` (`rcommerce-api:<store>` for a store) | `aud` of issued tokens, required on every token |
| `server.trust_forwarded_host` | `false` | Choose the store from `X-Forwarded-Host` (trusted reverse proxy only) |

## Catalogue Sync

A catalogue store publishes its products; merchant stores copy their assortment
from it. See [Catalogue sync](../deployment/catalogue-sync.md).

```toml
[catalogue]
publish_changes = false          # true in the catalogue store
# source_url = "postgres://catalogue_reader:secret@localhost:5432/rc_catalogue"
sync_interval_seconds = 300      # 0 = only POST /admin/catalogue/sync
```

| Key | Default | Description |
|-----|---------|-------------|
| `publish_changes` | `false` | Log product and category changes for the stores that sync from this database |
| `source_url` | none | Catalogue database to copy from; no sync without it |
| `sync_interval_seconds` | `300` | Seconds between automatic syncs; `0` = only on demand |

## Compatibility Configuration

```toml
[compatibility]
# Enable compatibility layer
enabled = true

# Default platform when can't be detected
default_platform = "woocommerce"

# WooCommerce compatibility
[compatibility.woocommerce]
enabled = true
# Legacy WooCommerce API support (older versions)
legacy_api = false
# Translate WordPress user IDs to R commerce customer IDs
translate_user_ids = true
# Supported endpoints
# endpoints = ["/wc-api/v3/products", "/wc-api/v3/orders", ...]

# Medusa.js compatibility
[compatibility.medusa]
enabled = true
# API endpoints
store_endpoint = "/store"
admin_endpoint = "/admin"
# Custom field mappings
# field_mappings = { medusa_field: "rcommerce_field" }

# Shopify compatibility (future)
[compatibility.shopify]
enabled = false
api_version = "2024-01"
```

## Feature Flags

```toml
[features]
# Enable/disable features at runtime

# Core features
products = true
orders = true
customers = true
payments = true
shipping = true

discounts = true
taxes = true
inventory = true

# Advanced features
returns = true
subscriptions = false           # Future feature
multi_vendor = false            # Marketplace features (future)
gift_cards = true

# API features
graphql_api = true
webhooks = true
realtime_updates = true        # WebSocket/subscription support

# Security features
two_factor_auth = false
ip_whitelist = false
api_key_scopes = true

# Performance features
caching = true
background_jobs = true
read_replicas = false
```

## Environment Overrides

All configuration options can be overridden via environment variables using the pattern:

```bash
RCOMMERCE_<SECTION>_<SUBSECTION>_<KEY>=value
```

Examples:
```bash
# Server
RCOMMERCE_SERVER_HOST=0.0.0.0
RCOMMERCE_SERVER_PORT=3000
RCOMMERCE_SERVER_WORKER_THREADS=8

# Database
RCOMMERCE_DATABASE_TYPE=postgres
RCOMMERCE_DATABASE_HOST=db.example.com
RCOMMERCE_DATABASE_POOL_SIZE=50

# Payment provider credentials
STRIPE_API_KEY=sk_live_xxx
AIRWALLEX_CLIENT_ID=your_client_id
AIRWALLEX_API_KEY=your_api_key

# Redis/Cache
RCOMMERCE_CACHE_REDIS_URL=redis://redis:6379
RCOMMERCE_CACHE_REDIS_POOL_SIZE=20

# Logging
RCOMMERCE_LOGGING_LEVEL=info
RCOMMERCE_LOGGING_FORMAT=json

# Security
RCOMMERCE_SECURITY_JWT_SECRET=your_secret_here
RCOMMERCE_SECURITY_API_KEY_SECRET_LENGTH=40

# Features
RCOMMERCE_FEATURES_SUBSCRIPTIONS=true
RCOMMERCE_FEATURES_MULTI_VENDOR=true
```

**Special Notes:**
- Environment variables override file configuration
- Arrays can be specified as comma-separated: `RCOMMERCE_SHIPPING_SUPPORTED_CURRENCIES=USD,EUR,GBP`
- Booleans: `true`, `false`, `1`, `0`
- Durations: `"30s"`, `"5m"`, `"1h"`, `"24h"`

## Complete Example Configuration

```toml
# Production configuration example
[server]
host = "0.0.0.0"
port = 8080
graceful_shutdown_timeout = "30s"
max_request_size = "10MB"
worker_threads = 0
rate_limit_per_minute = 1000

[database]
type = "postgres"
host = "prod-db.internal.example.com"
port = 5432
username = "rcommerce_prod"
password = "${DB_PASSWORD}"  # Use environment variable
ssl_mode = "require"
pool_size = 50
max_lifetime = "30min"

[payment]
default_gateway = "stripe"
test_mode = false

[payment.stripe]
enabled = true
secret_key = "${STRIPE_SECRET_KEY}"
webhook_secret = "${STRIPE_WEBHOOK_SECRET}"

[rate_limiting]
enabled = true
requests_per_minute = 60
trusted_proxies = ["127.0.0.1/32", "::1/128"]
max_forwarded_hops = 8
max_tracked_ips = 50000
login_ip_max_attempts = 30
login_pair_max_failures = 10
login_window_secs = 900

[shipping]
default_provider = "shipstation"

[shipping.shipstation]
api_key = "${SHIPSTATION_API_KEY}"
api_secret = "${SHIPSTATION_API_SECRET}"

[cache]
provider = "redis"
url = "redis://cache.internal.example.com:6379"
password = "${REDIS_PASSWORD}"
pool_size = 20

[notifications.email]
provider = "sendgrid"

[notifications.email.sendgrid]
api_key = "${SENDGRID_API_KEY}"

[logging]
level = "info"
format = "json"

[logging.file]
path = "/var/log/rcommerce/rcommerce.log"
rotation = "daily"
max_size = "100MB"
max_files = 10

[security]
api_key_prefix_length = 8
api_key_secret_length = 32

[security.jwt]
secret = "${JWT_SECRET}"

[cors]
enabled = true
allowed_origins = ["https://store.example.com", "https://admin.example.com"]
allow_credentials = true

[features]
products = true
orders = true
customers = true
payments = true
shipping = true
returns = true
discounts = true
taxes = true
inventory = true
caching = true
background_jobs = true
graphql_api = true
webhooks = true
```

---

This configuration reference covers all major configuration options for R commerce. For additional options, see the specific integration documentation (payment, shipping, etc.).
