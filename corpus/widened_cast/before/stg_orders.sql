select id, customer_id, cast(amount_cents as int) as amount_cents, status from raw_orders
