-- The project's own function: one row per copy, as generate_series makes them. It
-- returns rows, which nothing in a call to it says.
create function copies_of(n int) returns setof int language sql immutable as $$ select generate_series(1, n) $$;
create table raw_orders (id int, customer_id int, amount_cents int, status text);
insert into raw_orders values (1, 1, 1250, 'paid'), (2, 1, 300, 'refunded'), (3, 2, 999, 'paid');
create table raw_customers (id int, name text, region text);
insert into raw_customers values (1, 'Ada', 'eu'), (2, 'Lin', 'apac');
