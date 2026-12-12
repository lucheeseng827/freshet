select sum(amount_cents) as total_cents, customer_id, count(*) * 2 as orders
from stg_orders
group by customer_id
