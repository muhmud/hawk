# Transactions across stores

`transactions()` makes one transaction of writes to several stores, where all of it commits or
none does.

```lua
local shop = store("shop", { keep = "7d" })
shop:table("orders", orders)
local tm = transactions(shop, { bank = connect("hawk://db2:7070/bank") })

tm:run(function(tx)
  shop:table("orders"):insert { id = 1, amount = 5 }
  local amount = 5
  tx:with("bank", function() paid:insert { order = 1, amount = amount } end)
end)
```

- The store given first, `shop`, holds the manager's decisions. The function writes to it
  directly. The others are its participants, by the names that `tx:with()` uses.
- `tx:with(name, fn, ...)` prepares what `fn` writes in that participant, and gives what it
  returns. For a store that another hawk serves, `fn` runs there, as with `run()`.
- `tm:run(fn)` gives what `fn` returns. If `fn` fails, or one of the participants does, nothing
  is written anywhere. That is so also if `fn` catches the error.
- Once `shop` has committed, the transaction stands. A participant that cannot be reached then
  commits its part later. hawk warns, and the writes wait in `tm:pending()`.
- `tm:recover()` finishes what is left. It gives how many parts it `committed` and
  `rolled_back`, and the `errors` by participant. `transactions()` calls it too, so a program
  that starts again after a crash needs nothing more. To have it run from time to time:
  `shop:schedule("recover", "1m", function() tm:recover() end)`.
- A part that is prepared holds the rows it writes until it is committed or rolled back. A
  write to one of them fails at once.
- NOTE: what a part only read is not held. A transaction that decides by a row it does not write
  has to write that row too.
- NOTE: the program waits for each participant, and a server answers nobody else meanwhile, but
  for [SQL](sql.md) that only reads. The
  `timeout` of `connect()` bounds each wait. Two servers whose transactions use each other may
  wait for that long.
- Use `mirrors = { confirm = 1 }` or more on each store that has mirrors. Without it, a
  promotion can lose a decision, or a part that was prepared.
- Only one program manages the transactions of `shop` at a time, as only one can open it.

## PostgreSQL and MySQL

What `connect("postgres://...")` and `connect("mysql://...")` give can be participants. The
function given to `tx:with()` runs in this program, and uses the connection:

```lua
local billing = connect("postgres://ann:secret@db3/billing")
local tm = transactions(shop, { billing = billing })
tm:run(function(tx)
  shop:table("orders"):insert { id = 1, amount = 5 }
  tx:with("billing", function() billing:execute("insert into invoices values ($1, $2)", 1, 5) end)
end)
```

- PostgreSQL takes prepared transactions only with `max_prepared_transactions` above 0, which is
  not its default.
- In MySQL, `recover()` needs the user to have the privilege `XA_RECOVER_ADMIN`.
- In both, the locks of a prepared transaction are held until it ends, and other transactions
  wait for them.

## A participant of your own

A participant can be any table with these functions:

| Function | What it does |
| --- | --- |
| `prepare(self, id, fn, ...)` | Runs `fn(...)`, and keeps what it wrote so that it can surely be committed later, also after a crash. Gives what `fn` returns |
| `commit(self, id)` | Commits it. It may be called again for one that is committed |
| `rollback(self, id)` | Drops it. It may be called for an id that was never prepared |
| `prepared(self)` | A list of what is prepared, each with its `id` |

## Preparing by hand

A store, and what `connect()` gives, has the same four as methods:

```lua
shop:prepare("order:42", function() orders:insert { id = 42 } end)
shop:prepared()           -- { { id = "order:42", at = ..., changes = 1 } }
shop:commit("order:42")   -- true, or false if there is no such transaction
```

- `prepare()` runs its function whole. What it wrote is not seen until `commit()`.
- A prepared transaction lasts through restarts, and nothing ends it by itself.
- A table with versions, and one of columns, cannot be prepared.
- The schema of a table that a prepared transaction writes cannot change until it ends.
