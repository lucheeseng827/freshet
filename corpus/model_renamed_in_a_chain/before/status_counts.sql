select status, count(*) as orders
from order_status
group by status
