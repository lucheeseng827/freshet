select id, customer_id, cast(amount_cents as bigint) as amount_cents, status from raw_orders
