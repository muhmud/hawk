# Parts and workers

A program runs on one Lua, which uses one core. To use more, divide the program into
parts. Each part has a Lua of its own, on a thread of its own, and they run at the
same time:

```lua
-- hawk::api
workers(4)
local orders = require("tables").orders(store "data/shop")
local api = serve "http://:8080"
api:get("/orders/{id}", function(req) return orders:get(req.params.id) end)
api:post("/orders", function(req) return orders:insert(req:rows()) end)

-- hawk::cleanup
local orders = require("tables").orders(store "data/shop")
every("1h", function() orders:delete(|status == "cancelled"|) end)
```

- A line that is `-- hawk::` and a name begins a part, which goes on to the next such
  line. The name has letters, digits, `_` and `-`. Only comments may come before the
  first.
- Each `-f` is a part too: `hawk -f api.lua -f cleanup.lua`. NOTE: awk joins the files
  of several `-f` into one program, and hawk does not.
- `workers(n)` runs `n` copies of its part, up to 256. Call it first in the part. Copies
  beyond the number of cores make nothing faster.
- Parts start in the order written, each once the one before has run to its end, so a
  part can use the tables that an earlier one made. If one fails, hawk stops with its
  error. Requests are answered once every part has started, but for those whose route is
  there already.
- hawk stays up while any part serves, has a timer or follows. `exit()` in one ends all.

## What parts share

Parts share stores and servers. They share no variables, so a global that one sets is
`nil` in the others, and so are the copies of a part apart.

- **Helpers** go in a file that each part loads with `require()`. It looks beside the
  script first, then where Lua does. The file sees hawk's names, such as `schema`.
- **Stores** are shared by path. `store("memory:sessions")` is one in memory that parts
  share by its name, while `store()` is the part's own. The first part to open a store
  gives its options, and another may leave them out or give the same.
- **Tables** are declared by each part that writes them, in the same way. hawk compares the
  fields, the key, the indexes and the functions, such as checks, and refuses a
  difference by its name. Declare a table in one file that each part loads:

  ```lua
  -- tables.lua
  local M = {}
  function M.orders(shop)
    return shop:table("orders", schema({
      id = types.integer { serial = true },
      status = types.enum { "open", "cancelled" },
    }, { key = "id" }))
  end
  return M
  ```

- **Servers** are shared by address. A request goes to the part that has its route, and to
  a copy of it that is free. Two parts cannot have the same route. A `hawk://` or SQL
  connection stays with one copy of a part that offers its store.

## Writing a store from several parts

One Lua at a time writes a store. The others wait for their turn, in the order they came.
So there are no row locks, and a transaction never sees half of another. Parts that write
different stores do not wait for each other.

NOTE: what a part reads outside a transaction may have changed by the time it writes.
Put the read and the write in one transaction:

```lua
shop:transaction(function()
  local item = stock:get(1)
  if item.left == 0 then error("sold out") end
  stock:update { id = 1, left = item.left - 1 }
end)
```

- A transaction keeps the store's other writers waiting until it ends, so do slow work,
  such as an HTTP request, outside it.
- A transaction that writes a second store, within that of the first, may have to wait for
  a part that waits for it. hawk gives one of the two a `deadlock` error and undoes its
  transaction. hawk does not run it again. The program may.
- `on_commit()` hears the commits of every part. It has heard those of its own part by the
  time the write returns, and those of others soon after.

## What gets faster

- Handlers that compute: with 4 copies about 3.5 times as many requests, and with 8 about 5,
  on 8 cores that the client shares.
- Handlers that only look up a row: about 1.4 times with 4 copies, and no more with 8.
- Transactions that write different stores, with `sync = "none"`: 2.7 times with 4 stores.
- Writes to one store do not get faster. Single inserts from 8 copies are about a quarter
  slower than from one.
- Commits that wait for the disk are limited by it. Writes spread over 4 stores on one disk
  are slower than to one, as each store has a log of its own to sync.

## What has to run once

- `every()`, `on_commit()`, `follow()`, `schedule()`, `mcp()` and a store's `archive` and
  `bases` are errors in a part with `workers()`, as each copy would do them. Put them in a
  part of their own.
- A program of several parts is given no input: files on the command line and reading
  standard input are errors. Read files with `source()`.
- `-u`, `--repl` and `hawk mcp` take a program of one part.
