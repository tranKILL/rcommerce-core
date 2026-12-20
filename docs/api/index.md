# API Documentation

This section contains comprehensive documentation for the R Commerce REST and GraphQL APIs.

## Overview

R Commerce provides a complete API-first ecommerce platform with:

- **REST API** - Traditional HTTP endpoints for all operations
- **GraphQL API** - Flexible query language for efficient data fetching
- **Webhooks** - Real-time event notifications
- **Authentication** - JWT and API key-based security

## Quick Reference

| Document | Description |
|----------|-------------|
| [01-api-design.md](01-api-design.md) | API design principles, REST/GraphQL specifications |
| [02-error-codes.md](02-error-codes.md) | Complete error code reference |
| [03-cart-api.md](03-cart-api.md) | Shopping cart API endpoints |
| [04-coupon-api.md](04-coupon-api.md) | Coupon and discount API |
| [05-store-locations-api.md](05-store-locations-api.md) | Branches and pickup points: opening hours, open now, pickup time |
| [statistics.md](statistics.md) | Statistics and analytics API |
| [staff-roles.md](staff-roles.md) | Staff roles: partial admin access for back-office accounts |
| [10-staff-dashboard.md](10-staff-dashboard.md) | Staff dashboard, own rights, widgets and personal layouts, sorting staff lists |
| [11-price-history.md](11-price-history.md) | Price and promotion history per product, customer and promotion |
| [12-finance-and-marketing.md](12-finance-and-marketing.md) | Finance and marketing reports, projection, CSV exports |
| [13-till.md](13-till.md) | Till: sessions and Z reports, scanned codes, card terminal, baskets and sales |
| [14-two-factor.md](14-two-factor.md) | Two-step sign-in: passkeys, authenticator apps, recovery codes, staff policy |
| [15-stock-alerts.md](15-stock-alerts.md) | Stock alerts: told when a product is in stock at a branch |
| [16-marketing-consent.md](16-marketing-consent.md) | Marketing consent with proof, unsubscribe links, the e-mail list |
| [17-cart-reminders.md](17-cart-reminders.md) | Reminders of carts left without an order, and what they brought |
| [18-push-notifications.md](18-push-notifications.md) | Push notifications to the mobile apps: devices, Firebase Cloud Messaging |
| [19-shop-orders.md](19-shop-orders.md) | Web orders e-mailed to the shop that prepares them, with a printable order slip |
| [20-content-blocks.md](20-content-blocks.md) | Storefront texts staff edit: home banner and sections, footer, titles and descriptions |
| [21-articles-and-media.md](21-articles-and-media.md) | News, building guides, their categories and products, uploaded pictures |
| [22-product-links.md](22-product-links.md) | Product documents (technical sheets, declarations...) and the outside link checker |
| [23-promotion-preview.md](23-promotion-preview.md) | What a draft promotion would do: reach, prices, example carts, overlaps |
| [24-offline-catalogue.md](24-offline-catalogue.md) | The catalogue apps keep on the device: version and pages of codes, titles, prices |
| [25-suspicious-sign-ins.md](25-suspicious-sign-ins.md) | Sign-ins recorded and scored: owner e-mails, "This wasn't me", extra step or refusal, recent sign-ins |
| [admin-sessions.md](admin-sessions.md) | Browser admin sign-in, two-factor sign-in, re-confirmation |

## API Endpoints

### Core Resources

- **Products** - Catalog management, variants, inventory
- **Orders** - Order lifecycle, fulfillment, refunds
- **Customers** - Customer accounts, addresses, groups
- **Cart** - Shopping cart operations
- **Coupons** - Discount codes and promotions
- **Payments** - Payment processing and refunds
- **Statistics** - Analytics, reporting, and metrics

### Authentication

All API requests require authentication via:
- **JWT Token** - For customer/user sessions
- **API Key** - For server-to-server integration

See [Authentication](../development/cli-reference.md#api-key-management) for details.

## Getting Started

1. Review the [API Design](01-api-design.md) document
2. Check [Error Codes](02-error-codes.md) for response handling
3. Set up [Authentication](../development/cli-reference.md#api-key-management)
4. Explore specific endpoint documentation

## External References

- [API Reference (Website)](https://github.com/creativebastard/rcommerce)
- [Postman Collection](https://github.com/creativebastard/rcommerce/tree/main/docs/postman)
