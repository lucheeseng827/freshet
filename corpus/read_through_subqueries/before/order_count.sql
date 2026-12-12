select c.id, (select count(*) from stg_orders o where o.customer_id = c.id) as orders
from stg_customers c
