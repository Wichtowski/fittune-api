-- Products whose values AI estimated from the name, brand or a photo rather than read from a label
ALTER TABLE food_products DROP CONSTRAINT food_products_source_check;
ALTER TABLE food_products ADD CONSTRAINT food_products_source_check
    CHECK (source IN ('manual', 'off', 'ocr', 'ai', 'estimate'));
