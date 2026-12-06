select customer_id, sum(amount) as total_cents
from stg_orders
group by customer_id
