with stg_orders as (select id from stg_orders where status = 'paid')
select id from stg_orders
