create table raw_orders (id int, customer_id int, amount_cents int, status text);
insert into raw_orders values (1, 1, 1250, 'paid'), (2, 1, 300, 'refunded'), (3, 2, 999, 'paid');
create table raw_customers (id int, name text, region text);
insert into raw_customers values (1, 'Ada', 'eu'), (2, 'Lin', 'apac');
-- A table the warehouse still has, under the misspelled name.
create table stg_ordrs (id int, status text);
insert into stg_ordrs values (1, 'pending');
