select c.id from stg_customers c
where exists (select 1 from stg_orders o where o.customer_id = c.id and o.amount > 20)
