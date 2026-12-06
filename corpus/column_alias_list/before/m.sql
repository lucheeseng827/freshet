select * from (select id, customer_id, amount_cents from raw_orders) as t(id, a, b)
