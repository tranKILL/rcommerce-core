# Inventory API (stock management)

Back-office routes for stock per location. All of them sit behind the admin
middleware and also accept callers holding the `inventory:read` /
`inventory:write` scope.

Stock is tracked in two places that always move together:

- `inventory_levels`: one row per product (or variant) and location;
  `available` is the free stock, `reserved` the stock committed to orders and
  not yet shipped.
- `products.inventory_quantity` (and `product_variants.inventory_quantity`):
  the total the cart checks.

Every change below updates both and writes a `stock_movements` row, in one
transaction. Free stock never goes below zero.

## Stock levels

`GET /api/v1/admin/inventory/levels`

| Query | Meaning |
|---|---|
| `location_id` | Only this location |
| `product_id` | Only this product (all its variants) |
| `q` | Title, product SKU or variant SKU contains (case-insensitive) |
| `low_only=true` | Only rows at or below their reorder point |
| `page`, `per_page` | 50 per page by default, at most 200 |

```json
{
  "levels": [{
    "id": "…", "product_id": "…", "variant_id": null, "sku": "BLK-39", "title": "Concrete block 39x19x14",
    "location_id": "…", "location_code": "MAIN", "location_name": "Main warehouse",
    "available": 2400, "reserved": 120, "incoming": 0,
    "reorder_point": 200, "reorder_quantity": 1000,
    "last_counted_at": null, "updated_at": "2026-11-09T08:00:00Z"
  }],
  "pagination": {"page": 1, "per_page": 50, "total": 1, "total_pages": 1}
}
```

`PATCH /api/v1/admin/inventory/levels/:id` sets `{"reorder_point": 200, "reorder_quantity": 1000}`
(both ≥ 0) and returns `{"level": …}`.

## Adjustments

`POST /api/v1/admin/inventory/adjustments`

```json
{"product_id": "…", "variant_id": null, "location_id": "…", "quantity": -3, "reason": "damage", "notes": "pallet dropped"}
```

`quantity` is the change (never 0). `reason` is one of:

| Reason | Direction | Movement type |
|---|---|---|
| `correction` | either | `in` / `out` |
| `count` | either | `in` / `out` |
| `damage` | remove only | `lost` |
| `found` | add only | `found` |
| `return` | add only | `return` |

Returns `201 {"level": …}`. `400` when the reason does not allow the direction
or free stock would go below zero; `404` for an unknown product, variant (of
that product) or location.

## Goods receipts

`POST /api/v1/admin/inventory/receipts`

```json
{
  "location_id": "…",
  "reference": "Delivery note 4711",
  "notes": null,
  "lines": [{"product_id": "…", "variant_id": null, "quantity": 40, "cost_per_unit": "2.10"}]
}
```

1 to 500 lines, each with a positive quantity. All lines are booked or none.
The first receipt of a product at a location creates its stock level; a
`cost_per_unit` updates the level's unit cost. Returns
`201 {"levels": [...]}` in line order.

## Lookup by code

`GET /api/v1/admin/inventory/lookup?code=` (`inventory:read`)

What a scanned or typed code names: a variant first (its own GTIN or SKU),
then a product. GTINs compare in their 13-digit form, so an 8, 12, 13 or
14-digit scan finds the item; SKUs ignore case. No till session is needed
(compare `/admin/pos/lookup`). `404` when nothing matches.

```json
{
  "product": {"product_id": "…", "variant_id": null, "title": "Concrete block 39x19x14",
              "variant_title": null, "sku": "BLK-39", "gtin": "5410000000017",
              "price": "1.29", "is_active": true, "image": "https://…/block.jpg"},
  "stock": [{"location_id": "…", "location_code": "MAIN", "location_name": "Main depot",
             "available": 2400, "reserved": 40, "incoming": 0, "last_counted_at": null}]
}
```

`stock` lists every active location, with zeros where the item has none.

## Transfers between locations

| Route | Does |
|---|---|
| `GET /api/v1/admin/inventory/transfers?location_id&direction=in\|out&status&page&per_page` | Transfers to or from a location, newest first, with their lines (`{"transfers": […], "total": n}`) |
| `POST /api/v1/admin/inventory/transfers` | Prepare one (`201`, status `open`) |
| `GET /api/v1/admin/inventory/transfers/:id` | One transfer |
| `POST /api/v1/admin/inventory/transfers/:id/ship` | Ship an open transfer |
| `POST /api/v1/admin/inventory/transfers/:id/receive` | Receive a shipped transfer |
| `POST /api/v1/admin/inventory/transfers/:id/cancel` | Cancel an open transfer |

```json
{"from_location_id": "…", "to_location_id": "…", "note": "for a site order",
 "lines": [{"product_id": "…", "variant_id": null, "quantity": 8}]}
```

- The two locations differ; 1 to 500 lines, each 1 to 100000 units (lines of
  the same item are added up). Numbers run `TR-000001`, `TR-000002`…
- **Ship** takes the units out of the sender's free stock (`400` when it has
  too few of any line) and adds them to the receiver's `incoming`.
- **Receive** `{"lines": [{"line_id": "…", "received": 7}]}`: lines not listed
  arrived in full (`{}` when everything arrived; a body that does not parse is
  refused); `received` is 0 to the line's quantity. What arrived enters
  the receiver's free stock and `incoming` drops by the shipped quantity; a
  shortfall stays visible on its line (`quantity` 8, `received` 7).
- Each step is allowed once, in order (`409` otherwise): ship and cancel need an
  `open` transfer, receive a `shipped` one.
- Movements: reason `transfer`, movement type `transfer`, the transfer number
  as `reference`, at both ends.

## Stock counts

| Route | Does |
|---|---|
| `GET /api/v1/admin/inventory/counts?location_id&status` | Counts, newest first, without lines |
| `POST /api/v1/admin/inventory/counts` `{"location_id": "…", "note": "…"}` | Start one (`201`; `409` while one is open at that location) |
| `GET /api/v1/admin/inventory/counts/:id` | The count with its lines |
| `POST /api/v1/admin/inventory/counts/:id/lines` | Record a scan or a typed quantity |
| `POST /api/v1/admin/inventory/counts/:id/apply` | Book the differences and close the count |
| `POST /api/v1/admin/inventory/counts/:id/cancel` | Close it without booking anything |

- **Lines** `{"product_id": "…", "variant_id": null, "quantity": 1, "mode": "add"}`:
  `add` adds the quantity (a scan adds 1; a negative number undoes scans,
  never below 0), `set` replaces it (0 to 1000000).
- Each line shows `counted`, `expected` (on the books when the line was last
  counted: free plus reserved, since goods held for orders are still on the
  shelf), `reserved` (now) and `difference` (`counted - expected`). Stock that
  moves after an item was counted (a sale, a delivery) is therefore not taken
  for a counting gain or loss.
- **Apply** locks the counted items, books every difference on top of the
  stock as it is then, in one transaction (reason `count`, movement `in` or
  `out`), and sets each level's `last_counted_at`. It is refused (`409`,
  naming the lines) while a line would leave fewer units than orders reserve:
  sort those orders out, or recount, first.
- Lines, apply and cancel need an `open` count (`409` otherwise).

## Movement history

`GET /api/v1/admin/inventory/movements?location_id&product_id&from&to&page&per_page`

Newest first. `from` / `to` are RFC 3339 timestamps (`to` exclusive).

```json
{
  "movements": [{
    "id": "…", "product_id": "…", "variant_id": null, "sku": "BLK-39", "title": "Concrete block 39x19x14",
    "location_id": "…", "location_code": "MAIN", "quantity": -3, "movement_type": "lost",
    "reason": "damage", "reference": null, "notes": "pallet dropped", "cost_per_unit": null,
    "created_by": "…", "created_at": "2026-11-09T08:05:00Z"
  }],
  "pagination": {"page": 1, "per_page": 50, "total": 2, "total_pages": 1}
}
```

Movements written by orders (refund restock, for example) have `reason` and
`created_by` set to `null`.
