with o as (select id, customer_id, amount_cents, status, 2 as copies from raw_orders)
select id, customer_id, amount_cents, status, generate_series(1, copies) as copy from o
