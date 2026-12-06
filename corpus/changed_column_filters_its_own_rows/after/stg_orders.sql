with o as (select id, customer_id, amount_cents / 10 as amount, status from raw_orders)
select id, customer_id, amount, status from o where amount > 5
