select status, count(*) as orders
from order_statuses
group by status
