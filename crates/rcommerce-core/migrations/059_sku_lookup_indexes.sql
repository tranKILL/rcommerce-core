-- Every one-word catalogue search first looks for a product with that reference
-- (catalog_i18n SEARCH_SKU: lower(sku) = lower($1) on products and variants).
-- Without these indexes each search read every product and variant row.
CREATE INDEX IF NOT EXISTS idx_products_sku_lower ON products (lower(sku));
CREATE INDEX IF NOT EXISTS idx_product_variants_sku_lower ON product_variants (lower(sku));
