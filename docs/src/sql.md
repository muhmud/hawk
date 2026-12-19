# Serving SQL

A store can be served as a PostgreSQL database, for `psql`, for the drivers of any language
and for the tools that read from PostgreSQL:

```lua
local shop = store "data/shop"
shop:table("orders", schema({
  id = types.integer, customer = types.text, total = types.decimal, day = types.date,
}, { key = "id", index = { "customer" } }))

serve("postgres://:5432", { token = env.TOKEN }):store("shop", shop)
```

```sh
PGPASSWORD=$TOKEN psql -h 127.0.0.1 -U ann shop \
  -c "select customer, sum(total) from orders group by customer order by 2 desc limit 10"
```

- `server:store(name, shop, { timeout = "5s", memory = "64MB" })` offers a store as the
  database `name`, with limits on each statement. Left out, they are 30 seconds and 256 MB.
  `memory` limits the rows of an answer, and not what a sort, a join or a group holds on the
  way to it.
- `token` is the password. Any user name does.
- NOTE: the protocol is not encrypted yet and sends the password as it is, so `serve()`
  refuses an address that is not this machine's own. Reach another machine through a tunnel,
  e.g. `ssh -L 5432:localhost:5432 db`.
- Statements that only read run on threads of their own, one for each core, so they go on
  while a handler is busy. Each sees every commit that a client was told of before it was
  sent. Writes run one at a time, on the thread that runs the program. So do these reads:
  - those of `pg_catalog` and `information_schema`;
  - those of a table in columns, or of one whose schema has versions, or a function inside a
    list or an object;
  - those of a mirror, or of a store with `confirm`;
  - sometimes the first after a write, where none came for a while before it.
- The program declares tables and indexes, in their schemas. SQL cannot: `create`, `alter` and
  `drop` are refused.
- A store can be served over HTTP, as `hawk://` and as `postgres://` by one program, with a
  `serve()` for each.

## Transactions

A transaction is what comes in one round trip. hawk keeps none open between two, so that no
client can hold up the others.

- A statement alone is a transaction, as in PostgreSQL. So are statements sent together, e.g.
  by `psql -c "begin; ...; commit"`, or by a driver's pipeline.
- A `begin` that is sent alone is accepted, and the reads after it are answered. Each sees the
  store as it is then. A write in it is refused with the code `0A000`, unless the `commit`
  comes with it.
- NOTE: some drivers send a `begin` before the first statement unless told not to, so writes
  through them need autocommit, e.g. `autocommit=True` in psycopg. JDBC starts with it on.
- Where a transaction has to read and then decide, use a function of the program, over
  [`hawk://`](serving.md#other-hawks) or HTTP.
- `set transaction`, `for update` and the like are accepted and do nothing: each transaction
  runs alone.

## What is there

- `select` with joins of all kinds, `where`, `group by` with `rollup`, `cube` and
  `grouping sets`, `having`, `distinct`, `distinct on`, `order by`, `limit` and `offset`,
  `with`, `values`, `union`, `intersect` and `except`.
- Subqueries in `from`, `in`, `exists` and as values. One that reads the query around it does
  so by equalities, as in `where o.customer = c.id`. In `exists` it may add other tests.
- Window functions, aggregates with `filter` and `distinct`, and the usual functions of text,
  numbers, dates and times.
- `insert` with `on conflict`, `update` and `delete`, each with `returning`. A table in columns
  takes `insert` alone.
- Parameters, prepared statements, the binary form of values, portals read in parts, and
  cancelling.
- `pg_catalog` and `information_schema`, as far as `psql`'s `\d` and most tools read them.
- Not there: `with recursive`, `lateral`, `intersect all` and `except all`, `update ... from`,
  `delete ... using`, changing a row's key, `copy`, savepoints, `declare`, views and functions
  of your own.

An error has PostgreSQL's code for it, e.g. `23505` for a key that a row has already, so that a
driver raises what it does with PostgreSQL.

## Types

| In the schema | In SQL |
|---|---|
| `integer` | `bigint` |
| `number` | `double precision` |
| `decimal`, `int128` | `numeric` |
| `text`, `enum`, `money`, `ip` | `text` |
| `boolean` | `boolean` |
| `date`, `time`, `duration` | `date`, `time`, `interval` |
| `datetime`, `timestamp` | `timestamp`, `timestamptz` |
| `uuid`, `bytes` | `uuid`, `bytea` |
| `any`, `list`, objects | `jsonb` |

- Text is in the order of its bytes, as with PostgreSQL's collation `C`, and an enum in the
  order of its labels.
- Times are in UTC.

## Speed

- A query, an update or a delete that gives the whole key finds its row with no plan. Others
  use the key's order and the indexes as [stores](stores.md) do.
- A join reads its tables whole, less what the `where` leaves out of each, and column tables
  from the smallest to the largest. Where the keys are whole numbers, an inner join drops a
  row as it is read if the table before has no row to pair it with.
- `exists` and `in (select ...)` over column tables are joins too, and so is `not exists`.
- Statements with the same text are planned once.
