create table raw_orders (id int, customer_id int, amount_cents int, status text);
insert into raw_orders values (1, 1, 1250, 'paid'), (2, 1, 300, 'refunded'), (3, 2, 999, 'paid');
create table raw_customers (id int, name text, region text);
insert into raw_customers values (1, 'Ada', 'eu'), (2, 'Lin', 'apac');
create schema if not exists elsewhere;
drop table if exists elsewhere.stg_orders;
create table elsewhere.stg_orders (id int, amount_cents int);
insert into elsewhere.stg_orders values (7, 70);
