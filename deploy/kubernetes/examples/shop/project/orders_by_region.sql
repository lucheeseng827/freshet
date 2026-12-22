select c.region, o.order_day, count(*) as orders
from stg_orders o
join stg_customers c on o.customer_id = c.customer_id
group by c.region, o.order_day
