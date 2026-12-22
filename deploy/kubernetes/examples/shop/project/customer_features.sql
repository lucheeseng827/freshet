select l.customer_id, l.ltv, l.orders, c.region
from customer_ltv l
join stg_customers c on l.customer_id = c.customer_id
