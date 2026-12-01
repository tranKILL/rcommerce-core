# Offline catalogue

Public routes for apps that keep the catalogue on the device, so staff and
customers can look products up without a network. They carry the facts the
product pages already show: codes, title, price excl. VAT, first picture and
main category. No stock: exact stock stays behind `inventory:read`
(`/admin/inventory/lookup`).

## Version

`GET /api/v1/catalogue/offline/version?lang=fr`

```json
{"version": "5d41402abc4b2a76b9719d911017c592", "count": 10412}
```

`version` is a hash of every row below in that language: it changes when a
title, code, price, picture or category changes, and not on every sale. An app
keeps the version it last stored and fetches the pages again only when it
differs. The server keeps each language's version until the catalogue changes:
it answers from memory for 30 seconds after each check, then compares a cheap
stamp of the catalogue, and hashes the rows again only when that moved (or
after ten minutes). A change can therefore take up to 30 seconds to show.

## Pages

`GET /api/v1/catalogue/offline?lang=fr&after=&limit=2000`

```json
{
  "items": [{
    "product_id": "…", "variant_id": null, "sku": "BLK-39", "gtin": "5410000000017",
    "title": "Bloc béton 39x19x14", "variant_title": null, "price": "1.29", "currency": "EUR",
    "slug": "bloc-beton-39x19x14", "image": "https://…/block.jpg", "category": "Maçonnerie"
  }],
  "next": "3f2b….00000000000000000000000000000000"
}
```

- One row per active variant, or one per active product without variants;
  inactive products are left out.
- Texts in `lang`, base texts where a product has no translation.
- Up to 2000 rows a page (`limit` 1 to 2000). Pass `next` as `after` until it
  is `null`.
- `gtin` is stored as entered; compare codes in their 13-digit form (8, 12 and
  14-digit scans padded or trimmed), as the staff lookup does.
- Answers carry `Cache-Control: public, max-age=60`.

## Keeping a copy

1. Read the version; stop if it equals the stored one.
2. Read every page into a new table.
3. Read the version again: if it changed meanwhile, start over (at most a few
   times); otherwise replace the stored table and version in one transaction.
