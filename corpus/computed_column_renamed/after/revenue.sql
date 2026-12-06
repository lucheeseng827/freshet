select customer_id, sum(amount_usd) as total
from stg_orders
group by customer_id
