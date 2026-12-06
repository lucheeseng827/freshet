select customer_id, sum(amount_cents) as total_cents
from stg_order_lines
group by customer_id
