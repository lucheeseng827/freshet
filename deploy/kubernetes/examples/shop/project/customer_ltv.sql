select customer_id, sum(amount) as ltv, count(*) as orders
from stg_orders
group by customer_id
