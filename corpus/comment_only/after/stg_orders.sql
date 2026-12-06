-- Orders as the app writes them. Not from stg_customers.
select id, customer_id, /* in cents */ amount_cents, status
from raw_orders -- every order, refunded ones too
