create table raw_orders (id int, customer_id int, amount_cents int, status text, currency text);
insert into raw_orders values (1, 1, 1250, 'paid', 'EUR'), (2, 1, 300, 'refunded', 'EUR'), (3, 2, 999, 'paid', 'SGD');
create table raw_customers (id int, name text, region text);
insert into raw_customers values (1, 'Ada', 'eu'), (2, 'Lin', 'apac');
