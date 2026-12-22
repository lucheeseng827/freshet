with o as (select id, customer_id, amount_cents, status, 1 as copies from raw_orders)
select id, customer_id, amount_cents, status, copies_of(copies) as copy from o
