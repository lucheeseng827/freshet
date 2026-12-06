select id, customer_id, amount_cents, status, amount_cents / 100.0 as amount from raw_orders
