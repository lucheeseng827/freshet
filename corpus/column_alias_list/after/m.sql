select * from (select id, customer_id, amount_cents * 2 from raw_orders) as t(id, a, b)
