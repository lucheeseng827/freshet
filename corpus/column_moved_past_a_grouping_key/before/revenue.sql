select customer_id, sum(amount_cents) as total_cents, count(*) as orders
from stg_orders
group by customer_id
