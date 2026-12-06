select customer_id, sum(amount) as total
from stg_orders
group by customer_id
