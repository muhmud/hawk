# PostgreSQL and MySQL

`connect()` with the address of a PostgreSQL or MySQL database gives a connection to it, for
its rows to be used as any other source's.

```lua
local db = connect("postgres://ann:secret@db3:5432/billing", { timeout = "10s" })

db:query("select * from invoices where day >= $1", date("2026-12-01"))
  :join(source "customers.csv", "customer")
  :write("invoices.csv")

db:execute("update invoices set paid = true where id = $1", 42)

db:transaction(function()
  db:execute("insert into payments values ($1, $2)", 42, 5)
  db:execute("update invoices set paid = true where id = $1", 42)
end)
```

- `db:query(sql, ...)` gives a stream. Its rows are read whole before it returns, so let the
  database filter and sum a large table.
- `db:execute(sql, ...)` gives how many rows the statement changed.
- What follows the statement are its parameters: `$1` and `$2` in PostgreSQL, `?` in MySQL.
  Give values this way, and never in the text of the statement. A table goes as JSON.
- `db:transaction(fn)` commits what `fn` did if it returns, and rolls it back if it fails.
- A password with characters such as `@` has them as `%40` in the address.
- Numbers, text, dates, times, UUIDs, bytes, JSON and PostgreSQL's arrays come as hawk's own
  values. Any other type comes as its text. MySQL's booleans are 0 and 1.
- The session is in UTC.
- A connection that breaks fails its statement, or its whole transaction. The next one connects
  again.
- NOTE: the connection is not encrypted. Use it on one machine or a network that you trust.
- To have hawk be the database, see [Serving SQL](sql.md).
- For transactions that also write to hawk's stores, or to both databases, see
  [Transactions across stores](transactions.md).
