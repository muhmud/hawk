select 1
select 1 + 2 * 3 as x, 'a' || 'b', null, true, 1.50, 7 / 2, 7 / 2.0, 7 % 3, -7 / 2, 2 ^ 3
select count(*) from orders
select count(*), count(discount), sum(total), min(total), max(total), sum(items), min(day), max(at) from orders
select avg(items), avg(total), avg(discount) from orders
select status, count(*), sum(total) from orders group by status order by status
select status, count(*) as n from orders where total > 50 group by status having count(*) > 10 order by n desc, status
select * from orders where id = 5
select * from orders where id = 5 and status = 'sent'
select id, total from orders where id = 5000
select id, total * 2 as twice from orders where customer = 8 order by id
select id from orders where status = 'paid' and total < 20 order by id limit 5
select id from orders order by id desc limit 3
select id from orders order by id limit 3 offset 4
select id, discount from orders order by discount desc, id limit 10
select id, discount from orders order by discount asc nulls first, id limit 10
select o.id, c.name from orders o join customers c on c.id = o.customer where o.total > 130 order by o.id
select o.id, c.name from orders o left join customers c on c.id = o.customer where o.id < 80 order by o.id
select c.id, count(o.id) from customers c left join orders o on o.customer = c.id and o.total > 100 group by c.id order by c.id
select c.name, count(o.id) from customers c left join orders o on o.customer = c.id group by c.id order by c.id
select c.id, o.id from customers c full join orders o on o.customer = c.id where coalesce(o.id, 0) < 20 order by 1, 2
select c.id, o.id from orders o right join customers c on o.customer = c.id and o.id < 30 order by 1, 2
select count(*) from customers a, customers b where a.id < b.id
select a.id, b.id from customers a left join customers b on a.id > b.id + 55 order by 1, 2
select city, count(*) from customers group by city order by city
select distinct city from customers order by city nulls first
select distinct on (customer) customer, id, total from orders order by customer, total desc, id limit 20
select id, case when total > 100 then 'big' when total > 50 then 'mid' else 'small' end as size from orders where id < 40 order by id
select id from orders where status in ('new', 'paid') and customer in (1, 2, 3) order by id
select id from orders where customer not in (select id from customers) order by id
select id from customers where id in (select customer from orders where total > 130) order by id
select id from customers c where exists (select 1 from orders o where o.customer = c.id and o.total > 130) order by id
select id from customers c where not exists (select 1 from orders o where o.customer = c.id) order by id
select id, (select count(*) from orders o where o.customer = c.id) as n from customers c order by id
select id, (select sum(total) from orders o where o.customer = c.id and o.status = 'new') as n from customers c order by id
select id, (select max(total) from orders) from customers where id < 3 order by id
select id, (select o.id from orders o where o.customer = c.id order by o.total desc, o.id limit 1) from customers c order by id
select o.id from orders o where o.total > (select avg(total) * 1.8 from orders) order by o.id
select o.id from orders o where exists (select 1 from orders p where p.customer = o.customer and p.id <> o.id and p.total > o.total + 130) order by 1
select * from (select customer, sum(total) as t from orders group by customer) as x where t > 600 order by t desc, customer
with big as (select * from orders where total > 120) select status, count(*) from big group by status order by 1
with a as (select 1 as x), b as (select x + 1 as y from a) select a.x, b.y from a, b
select id, row_number() over (partition by status order by total desc, id) as r from orders where id < 50 order by id
select id, rank() over (order by items), dense_rank() over (order by items), sum(total) over (partition by customer order by id) from orders where id < 60 order by id
select id, lag(total) over (order by id), lead(total, 2, 0) over (order by id), first_value(id) over (partition by status order by id) from orders where id < 30 order by id
select id, sum(total) over (order by id rows between 2 preceding and current row) from orders where id < 30 order by id
select day, count(*), sum(count(*)) over (order by day) from orders where id < 300 group by day order by day
select id from orders where id < 5 union select id from orders where id < 8 order by 1
select id from orders where id < 5 union all select id from orders where id < 3 order by 1
select id from orders where id < 5 intersect select id from orders where id > 2 order by 1
select id from orders where id < 5 except select id from orders where id > 2 order by 1
select extract(year from day), extract(month from day), extract(dow from day), extract(hour from at) from orders where id < 40 order by id
select date_trunc('month', at) as m, count(*) from orders group by 1 order by 1
select date_trunc('week', day)::date as m, count(*) from orders group by 1 order by 1
select day + 1, day - 3, day - date '2024-01-01', day + interval '1 month', at - interval '1 day', at + interval '90 minutes' from orders where id < 40 order by id
select at - timestamp '2024-01-01' from orders where id < 60 order by id
select day from orders where day >= date '2024-02-01' and day < date '2024-02-01' + interval '1 month' order by id
select id from orders where at between '2024-01-02' and '2024-01-03' order by id
select upper(name), length(name), lower(name), substring(name from 3 for 2), replace(name, 'a', 'o'), left(name, 3), right(name, 2), position('m' in name) from customers where id < 20 order by id
select trim('  a b '), ltrim('xxa', 'x'), rtrim('abb', 'b'), lpad('7', 3, '0'), rpad('7', 3, '0'), repeat('ab', 3), reverse('abc'), split_part('a,b,c', ',', 2), concat('a', null, 1), initcap('hello world')
select name from customers where name like 'name 1%' order by id
select name from customers where name ilike 'NAME _' order by id
select name from customers where name ~ '[13]$' order by id
select id from customers where city is null order by id
select id from customers where city is not null and city <> 'York' order by id
select id from customers where not (city = 'York') order by id
select coalesce(city, 'none'), nullif(city, 'York') from customers order by id
select greatest(1, 5, 3), least(2, null, 1), abs(-4), abs(-4.5), round(2.567, 2), round(2.5), ceil(1.2), floor(-1.2), sign(-3.0), trunc(2.9)
select round(total::numeric, 1), floor(total), ceil(total) from orders where id < 20 order by id
select sqrt(16), power(2, 10), exp(0), ln(1), mod(10, 3)
select sum(qty), avg(price), sum(price * qty), max(price) from stock
select warehouse, sum(price * qty) from stock group by warehouse order by warehouse
select warehouse, item, price from stock where warehouse = 3 order by item limit 5
select * from stock where warehouse = 3 and item = 7
select * from stock where item = 7 order by warehouse
select warehouse, count(*) from stock where qty is null group by 1 order by 1
select price, price + 1, price * 2, price / 3 from stock where warehouse = 1 order by item limit 8
select s.warehouse, sum(s.qty) filter (where s.item > 20), count(*) filter (where s.qty > 50) from stock s group by 1 order by 1
select status, customer, sum(total) from orders where customer < 4 group by rollup (status, customer) order by 1, 2
select status, items, count(*) from orders where items < 3 group by grouping sets ((status), (items), ()) order by 1, 2
select status, items, count(*) from orders where items < 2 group by cube (status, items) order by 1, 2
select count(distinct customer), count(distinct status) from orders
select string_agg(name, ', ') from (select name from customers where id < 5 order by id) x
select array_agg(id) from (select id from customers where id < 5 order by id) x
select bool_and(total >= 0), bool_or(total > 1000) from orders
select stddev(total), variance(total) from orders
select percentile_cont(0.5) within group (order by total) from orders
select sum(total) from orders where id < 0
select count(*) from orders where id < 0
select status, sum(total) from orders where id < 0 group by status
select sum(discount), count(discount) from orders where discount is null
select 1 where false
select 1 as a union select 2 order by a desc
values (1, 'a'), (2, 'b')
select * from (values (1, 'a'), (2, 'b')) as t(n, s) order by n desc
select x from generate_series(1, 10, 3) as g(x)
select '2024-01-31'::date + interval '1 month'
select cast('12' as int) + 1, '1.5'::float8, '1.5'::numeric, 12::text, 'true'::bool, 1.7::int, 2.5::int, 3.5::int
select id from orders where (customer, items) = (8, 1) order by id
select id from orders where id = any('{3,5,9}') order by id
select id from orders where id = any(array[3, 5, 9]) order by id
select total, total / 3 from orders where id < 10 order by id
select 1.1::float8 + 2.2::float8, 1e20::float8, 1e-7::float8, 100000.0::float8, 'nan'::float8
select id, total from orders o where customer = 3 and id between 10 and 500 order by total, id
select o.status, c.city, count(*) as n, sum(o.total) from orders o join customers c on o.customer = c.id where o.day >= '2024-01-20' group by o.status, c.city order by 1, 2 nulls first
select c.city, o.status, s.warehouse, count(*) from orders o join customers c on c.id = o.customer join stock s on s.item = c.id where s.qty > 40 group by 1, 2, 3 order by 1, 2, 3
select a.id, b.id from orders a join orders b using (customer) where a.id < 20 and b.id < 100 order by 1, 2
select customer, a.id, b.id from orders a join orders b using (customer) where a.id < 10 and b.id < 100 order by 1, 2, 3
select name from customers where id = (select max(id) from customers)
select max(id) + 1 from orders
select count(*) from (select distinct customer, status from orders) x
select id % 10 as k, count(*) from orders group by id % 10 order by k
select id % 10 as k, count(*) from orders group by k having sum(total) > 4000 order by 2 desc, 1
select sum(case when status = 'new' then total else 0 end), sum(case when status = 'new' then 1 else 0 end) from orders
select id from orders where total > 130 or (status = 'new' and items = 3 and customer < 20) order by id
select a.n from (select items as n, sum(total) as t from orders group by items) a where a.t = (select max(b.t) from (select items as n, sum(total) as t from orders group by items) b)
select current_date = now()::date
select id from orders where discount is distinct from 0.25 and id < 30 order by id
select name || ' of ' || coalesce(city, '?') from customers where id < 9 order by id
select 5 / 0
select 1 / (id - 5) from orders where id = 5
select nope from orders
select * from nope
select status, total from orders group by status
select 'a'::int
select 9223372036854775807 + 1
select id from customers group by name
select (select id from customers)
select sum(name) from customers
selec 1
select id from orders where status = 5
select a.id from customers a, customers b where id = 1
select count(*), sum(o.total) from orders o, customers c where (o.customer = c.id and c.city = 'York' and o.items < 3) or (c.city = 'Bath' and o.customer = c.id and o.items > 6)
select count(*) from orders where (items = 1 and total > 10) or items = 1
select sum(price * (1 - price)), sum(price * price * price), sum(2 - price), max(price * 0.5 + 1), min(-1 * price) from stock
select warehouse, sum(price * (1 - 0.05) * (1 + price)) from stock where price * 2 > 5.5 group by warehouse order by warehouse
select price * 99999999999 * 99999999999, price + 1.005 from stock where warehouse = 2 order by item limit 5
