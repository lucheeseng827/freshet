select id, name from stg_customers
where id in (select customer_id from stg_orders where status = 'paid')
