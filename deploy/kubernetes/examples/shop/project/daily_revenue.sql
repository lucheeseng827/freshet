select order_day, sum(amount) as revenue, count(*) as orders
from stg_orders
group by order_day
