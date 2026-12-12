select id, customer_id, amount_cents, status
from raw_orders
where status <> 'partly  refunded'
