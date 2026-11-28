-- Stock moved between locations, and stock counts. Like inventory_levels and
-- stock_movements, they go when their product, variant or location is deleted.

-- A transfer: open (being prepared) -> shipped (out of the sender, coming to
-- the receiver) -> received; an open transfer can be cancelled
CREATE TABLE IF NOT EXISTS stock_transfers (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    number TEXT NOT NULL UNIQUE,
    from_location_id UUID NOT NULL REFERENCES inventory_locations(id) ON DELETE CASCADE,
    to_location_id UUID NOT NULL REFERENCES inventory_locations(id) ON DELETE CASCADE,
    status TEXT NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'shipped', 'received', 'cancelled')),
    note TEXT,
    created_by UUID REFERENCES customers(id) ON DELETE SET NULL,
    shipped_by UUID REFERENCES customers(id) ON DELETE SET NULL,
    received_by UUID REFERENCES customers(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    shipped_at TIMESTAMPTZ,
    received_at TIMESTAMPTZ,
    CHECK (from_location_id <> to_location_id)
);
CREATE INDEX IF NOT EXISTS idx_stock_transfers_from ON stock_transfers (from_location_id, status);
CREATE INDEX IF NOT EXISTS idx_stock_transfers_to ON stock_transfers (to_location_id, status);
CREATE SEQUENCE IF NOT EXISTS stock_transfer_numbers;

CREATE TABLE IF NOT EXISTS stock_transfer_lines (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    transfer_id UUID NOT NULL REFERENCES stock_transfers(id) ON DELETE CASCADE,
    product_id UUID NOT NULL REFERENCES products(id) ON DELETE CASCADE,
    variant_id UUID REFERENCES product_variants(id) ON DELETE CASCADE,
    quantity INTEGER NOT NULL CHECK (quantity > 0),
    -- Units that arrived (NULL until received; less than quantity = shortfall)
    received INTEGER CHECK (received >= 0)
);
CREATE INDEX IF NOT EXISTS idx_stock_transfer_lines_transfer ON stock_transfer_lines (transfer_id);

-- A stock count at one location: open while staff scan, then applied (the
-- differences booked) or cancelled. One open count per location.
CREATE TABLE IF NOT EXISTS stock_counts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    location_id UUID NOT NULL REFERENCES inventory_locations(id) ON DELETE CASCADE,
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'applied', 'cancelled')),
    note TEXT,
    created_by UUID REFERENCES customers(id) ON DELETE SET NULL,
    closed_by UUID REFERENCES customers(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    closed_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_stock_counts_one_open
    ON stock_counts (location_id) WHERE status = 'open';

CREATE TABLE IF NOT EXISTS stock_count_lines (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    count_id UUID NOT NULL REFERENCES stock_counts(id) ON DELETE CASCADE,
    product_id UUID NOT NULL REFERENCES products(id) ON DELETE CASCADE,
    variant_id UUID REFERENCES product_variants(id) ON DELETE CASCADE,
    counted INTEGER NOT NULL CHECK (counted >= 0),
    -- Units on the books (free + reserved) when the line was last counted:
    -- applying books counted - expected, so later sales stay booked
    expected INTEGER,
    counted_by UUID REFERENCES customers(id) ON DELETE SET NULL,
    counted_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_stock_count_lines_item
    ON stock_count_lines (count_id, product_id, COALESCE(variant_id, '00000000-0000-0000-0000-000000000000'::uuid));
