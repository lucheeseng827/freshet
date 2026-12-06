select customer_id, sum(amount_cents) as total_cents
from STG_ORDERS
group by customer_id
