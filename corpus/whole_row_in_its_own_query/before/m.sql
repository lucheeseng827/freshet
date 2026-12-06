with o as (select id, amount_cents * 2 as doubled from raw_orders) select id, doubled, to_jsonb(o) as doc from o
