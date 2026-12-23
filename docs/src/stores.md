# Stores

A store is a directory of tables that a program changes row by row and that keeps
them across runs. Each table has a schema with a `key`:

```lua
local order = schema({
  id    = types.integer { serial = true },
  name  = types.text,
  qty   = types.integer { min = 1, default = 1 },
}, { key = "id" })
local shop = store "data/shop"
local orders = shop:table("orders", order)
orders:insert { name = "ann" }              -- { id = 1, name = "ann", qty = 1 }
orders:update { id = 1, qty = 3 }
orders:rows():where |qty > 2|:write()
```

- `store(dir)` opens the store in `dir`, making it if there is none. One process at
  a time opens a store. `store()` is a store whose tables last as long as the
  program: its log is kept in memory, and pages that do not fit `--memory` go to a
  file under `--temp-dir`, which is removed at the end. `store(nil, { log = false })`
  keeps no log, for tables that are only changed in place. `store("memory:name")` is one
  that the [parts](parts.md) of a program share.
- `store(dir, { read_only = true })` opens a store that another process may have open
  for writing, e.g. to report on it or take a base from a script that cron runs. It
  is the store as of when it opens: what the writer had checkpointed, and the whole
  records of its log. It refuses writes, changes no file, and keeps readers' and
  schedules' positions only while it is open. Open it again for a newer state.
- `shop:table(name, schema)` declares a table. Its rows fit the schema, which fills
  them in and checks them as [Schemas](schemas.md) says. A `serial` field goes on from
  the largest value stored or written.
- `shop:table(name, schema, { partition = "customer" })` divides the rows by a field of
  the key, so that several [parts](parts.md#partitions) can write the store at once.
  Declaring a table again without it, or by another field, moves its rows.
- The store keeps each table's schema: each field's type and the constraints that
  have values, such as `min` and `matches`, and its key. Checks, defaults and
  generated fields are functions of the program, so the store does not keep them. A
  declaration that differs from the stored schema:
  - applies in place when every stored row still fits it: an optional field added,
    a field made optional, a bound widened or dropped, an enum given more labels, or
    an index added or dropped. A stored row reads `null` for a field added after it.
    A field added with a default, or generated, is filled in on the stored rows.
  - applies in place once every stored row passes it, when a stored row might not:
    a field made required, a bound narrowed, a pattern added, an enum's labels
    removed. Otherwise it fails, e.g. `t: 2 stored rows do not fit the schema, where
    qty's min is 15: ...`, naming some of them.
  - fails when it changes what stored rows mean: a field's type, dropped or renamed,
    a required field added without a default, fewer decimal places, or the key, e.g.
    `t: the schema does not fit the rows stored: qty changes from integer to text`.
    `shop:table(name, schema, { migrate = true })` converts the rows to the schema
    instead, in one commit, as `schema` converts any row, and fails if one does not
    convert. The log treats the migrated table as a new one, so `t:at()` cannot reach
    before the migration.
  - A table's fields keep the order they were stored in, and fields added come after
    them, so that no stored row is rewritten for a change in order.
- The script can hold a table's data too:
  - `shop:table("currencies", schema, { rows = { { code = "GBP", name = "Pound" }, ... } })`
    makes the table hold those rows and no others on every run. It inserts, updates
    and deletes to match, in one commit, and writes nothing when the table matches.
    Adding, editing or removing a value is editing the script. The rows give their
    keys. Nothing checks rows of other tables that refer to a row it deletes.
  - `{ seed = { ... } }` inserts the rows when the store makes the table, and never
    again, so the program may change them after.
  - `shop:once(name, fn)` calls `fn` as one transaction unless the store ran `name`
    before, and gives whether it ran, e.g. for a one-off fix to data. The store
    records the name in the same commit, so a `fn` that fails runs again next time.
- A version changes what a table's rows mean without converting the stored ones, e.g.
  a name split in two. Version 1 is the table as `shop:table(name, schema)` declares
  it. A later one names how a row converts from the version before it and back:

  ```lua
  local v1 = shop:table("people", schema({ id = types.integer, name = types.text }, { key = "id" }))
  local people = shop:table("people", schema({
    id = types.integer, first = types.text, last = types.text,
  }, { key = "id" }), {
    version = 2,
    up = function(r)
      local first, last = r.name:match("(%S+) (%S+)")
      return { id = r.id, first = first, last = last }
    end,
    down = function(r) return { id = r.id, name = r.first .. " " .. r.last } end,
  })
  ```

  - Each version holds its own rows, as the table `people@2` for version 2, and starts
    empty. A program declares each version the store holds, each after the one before
    it. A table whose family has a stored version the program leaves out takes no
    reads or writes, e.g. `people: the store holds version 2 of people, which the
    program does not declare`, as its reads would miss that version's rows.
  - A write lands in the version it is made through. An insert fails if any version
    declared has the key, e.g. `people@2: a row has this key`. An upsert or update
    moves the row: it is written to this version and removed from the one that had
    it. A delete by key removes the row from every version whose key fields are the
    same, with the same types.
  - `t:rows()` and `t:get(key)` of a version give its own rows and the others'
    converted: an older version's through `up()` of each version after it, a newer
    one's through `down()`. A version whose `up` or `down` is missing on the way is
    left out. Such a read holds the rows in memory and uses no index.
  - A version takes the indexes of the version before it whose fields it has, with
    the same types, besides those its schema gives. `drop = { "email" }` leaves one
    out. A unique index that versions share, the same fields with the same types,
    holds each value once across them, e.g. `people@2: a row has this email` when
    version 1 has that email. A unique index a version adds holds within it. Declaring a
    shared unique index fails if two versions hold the same value.
  - `v1:upgrade()` moves the rows of version 1, the lowest declared, into version 2,
    through version 2's `up()`, and drops version 1, in one commit. It gives how many
    rows moved. `shop:upgrade("people")` upgrades the lowest version declared, again
    and again, until only the newest is left, and gives how many rows moved in all.
    Each step is a commit of its own, so a step that fails, e.g. on a row whose
    `up()` errors, leaves the steps before it done, and calling it again goes on.
    A version above the lowest fails, e.g. `people@2: version 2 is not the lowest
    declared, 1, which upgrades first`. From then on the program declares version 2
    as the lowest, keeping its declaration as it is, and leaves version 1 out.
    Declaring it again fails, e.g. `people: version 1 is upgraded into version 2`.
    `upgrade` runs outside a transaction.
- A schema's `index` lists fields that the table finds rows by, besides its key, and
  `unique` lists fields that no two rows may share:

  ```lua
  local user = schema({
    id    = types.integer { serial = true },
    email = types.optional(types.text),
    name  = types.text,
  }, { key = "id", unique = { { "email", where = |email ~= nil| } }, index = { "name" } })
  ```

  - Each item is a field, a list of fields such as `{ "customer", "day" }`, or a list
    with `where`, which holds only the rows that pass it. A `where` is a lambda that
    hawk works out itself, as [Formats](formats.md) describes for Parquet, and
    `--explain` names one that Lua would run.
  - A null is a value, so a unique index holds one row at most without its fields. A
    `where` such as `|email ~= nil|` leaves those rows out, so any number may have
    none. A `where` also bounds what is unique, e.g. one open order per customer:
    `unique = { { "customer", where = |status == "open"| } }`.
  - A write that would give a unique index's values to a second row fails, e.g.
    `users: a row has this email`, which `crud` answers with 409.
  - An index is kept with the table, and changed in the same commit as its rows. An
    index added to a schema is built from the rows when the table is declared, which
    fails if the rows break it, leaving the table as it was. One dropped from a schema
    is dropped.
  - Numbers of the same value are the same key and the same in an index, whatever
    their kinds, so a unique `types.number` field holds `1` or `1.0`, not both, and a
    `types.decimal` key holds `12.5` or `12.50`. Keys order by value, so decimals,
    timestamps, dates, durations and money come in order, and a money key orders by
    its currency, then its amount.
  - A read finds its rows by an index when the `where`s that follow `t:rows()`
    compare its first fields with values, e.g. `orders:rows():where |customer == "ann"|`
    by an index on `customer`, or `|customer == "ann" and day >= 20|` by one on
    `{ "customer", "day" }`. A field of an index is compared with `==`, and the last
    one it uses may be compared with `<`, `<=`, `>` or `>=`. The fields may be of any
    kind but money, enums, lists and objects. An index with a
    `where` is used when the read's `where`s imply it. Rows still come in key order,
    and each still passes the `where`s. A value may be a local that holds it, as in
    `local who = "ann"; orders:rows():where |customer == who|`, unless another function
    assigns that local, or one that a type makes, as in `|due >= date("2024-03-01") - days(7)|`.
    Arithmetic goes on the side without the field: `|due + days(7) >= day|` reads every
    row.
  - Of the indexes a read can use, hawk takes the one whose rows fill the fewest of
    its pages, and reads every row instead where that index would read more than a
    fifth of its pages. `stream:explain()` gives what it chose, e.g.
    `orders by the index on customer: customer == "ann", about 1 of its 40 pages`.
    `t:rows { index = "customer, day" }` names the index to use, and fails if the
    `where`s do not let it, and `t:rows { index = false }` reads every row.
  - A read takes only the pages of a range of keys when the `where`s that follow
    `t:rows()` compare the key's first fields with values, in the same way, e.g.
    `|id >= 100 and id < 200|` for the key `id`, or `|region == "eu" and id > 5000|`
    for the key `{ "region", "id" }`. The fields must be of the kinds an index takes.
    A range is read in key order a page at a time, so hawk takes it over an index
    whose rows fill a larger share of its pages, e.g.
    `orders by its key: id >= 100 and id < 200, about 1 of its 3265 pages`.
    `t:update(test, changes)` and `t:delete(test)` find their rows the same way.
- `t:insert(row)` adds a row, and fails if its key is there. `t:upsert(row)` adds it
  or replaces the row with its key. `t:update(row)` changes the fields `row` gives of
  the row with its key, and fails if there is none. Each gives the row as stored. A
  row that does not fit fails with its problems, which a handler answers with 422.
- `t:insert` and `t:upsert` also take a stream or a list of rows, which they write
  in one transaction, and give how many rows there were. A stream is read first, and
  its null fields count as missing, so defaults fill them in.
- `t:merge(rows, options)` merges a stream or a list of rows into the table, as
  `merge()` of streams does, in one transaction, and gives how many rows it wrote.
  `key` is the table's key unless given; any other key reads the whole table. A
  merge that would change a row's key fails.
- `t:update(filter, changes)` changes every row that passes `filter`, which is what
  `where` takes, and gives how many. `changes` is a table of fields, where a function
  is called with the row, as in `t:update(|qty > 2|, { status = "paid", qty = |qty + 1| })`,
  or a function that changes a copy of the row or returns the fields to change. A
  lambda without parameters, such as `|qty + 1|`, is worked out without Lua where
  a `where` lambda would be. A function with a parameter is given a copy of the row,
  where a null is `null`, so Lua runs it.
  `t:delete(filter)` removes every row a function passes, and gives how many. Each is
  one transaction, over the table as it was when it began.
- `t:get(key)` gives the row with `key`, or `nil`, and `t:delete(key)` removes it and
  gives whether there was one. A key is the key field's value, such as `5` or `"5"`,
  a list of the values of several key fields, or a row that has them.
- `t:rows()` is a stream of the rows in key order. It reads the table as it was when
  the stream began, so rows that the program writes while it reads are not seen.
  `api:model("/data", { orders = orders:rows() })` lets clients query a table.
- `shop:table("events", event, { engine = "columns", order = "ts" })` makes a column
  table, whose rows are appended and read in order. Its schema has no index, and a key
  only as below.
  It holds its rows by column in blocks of 65,536, which reads take as batches, as
  they take `snapshot()`'s. A read from disk takes only the columns it needs, and skips
  the blocks that a `where` on their values rules out. The schema and `order` of a table
  on disk cannot change.

  - `t:append(rows)` adds a row, a list of rows or a stream's rows, all or none, and
    gives how many. In a `shop:transaction()`, they are taken back if it fails. A
    stream's rows are moved into blocks as they come, so a large file is best appended
    in one go: `t:append(source("events.csv"))`.
  - `t:rows()` is a stream of the rows as they were when it began.
  - `order` names a field, such as a time, that rows are read in order of. Rows held
    since the last block may come in any order, and are sorted. A late row, one before
    the newest in a block, goes into the block it falls in, which is written again
    with it. Rows of the same value keep the order they came in.
    Without `order`, rows are read as they were appended.
  - `t:freeze()` moves the rows held since the last block into a block, and `#t` is
    how many rows there are. Blocks made by freezes of a few rows are merged as more
    come, so that freezing often leaves few blocks.
  - `t:drop { before = value }` drops the rows whose `order` value is before `value`,
    and `t:drop()` drops every row. Each gives how many. What to keep is yours to
    decide, e.g. `events:drop { before = timestamp("2026-12-01") }`, which `every()` can run.
    A read that has begun still gives the rows it began with.
  - A schema with a key, e.g. `schema(fields, { key = "id" })`, makes a keyed column
    table, of which at most one row has each key. `t:append(rows)` then fails if a row
    has the key of one there is, `t:upsert(rows)` adds rows each in place of the row
    with its key, and `t:delete(key)` or `t:delete { key, ... }` deletes rows and gives
    how many there were. A key of several fields is a table of them.
    - A row of a block is not rewritten when it is deleted. It is marked, and reads
      pass over it. Once an eighth of a block's rows are marked, the block is written
      again without them. So an update writes a mark and a new row, not a block.
    - A key is found by the least and greatest key of each block, so only the blocks
      whose range holds it are read. That is about one block when keys rise with
      `order`, as ids given in time do, and every block when they do not.
    - A block with marked rows is read row by row, not as a batch.
- `shop:view(name, fn)` declares a view: a named stream that `fn` makes each time
  the view is read. `v:rows()` gives it, which `where`, `select` and the rest take
  further, as they do a table's rows, and an index serves it as it would the stream
  `fn` returns. `shop:view(name)` gives the view declared. The store does not keep a
  view, as `fn` is a function of the program, so a script declares it on each run.

  ```lua
  local open = shop:view("open_orders", function()
    return orders:rows():where |status == "open"|
  end)
  open:rows():where(|customer == "ann"|):write()
  api:crud("/open", open)
  ```

  `api:crud()` serves a view with `GET` alone, paged by `limit` and `offset`. Its
  function filters it, so another field in the query gets 400.
- `api:crud("/orders", orders)` serves a table over HTTP. Its key follows the path,
  one segment for each key field, as in `/orders/5`. `{ only = { "get" } }` serves
  only the methods listed.

  | route | does |
  | --- | --- |
  | `GET /orders` | the rows, in the format `Accept` asks for; `limit` and `offset` page them, and `?customer=ann` gives the rows whose field is that |
  | `GET /orders/5` | the row, or 404 |
  | `POST /orders` | adds the row or rows of the body in one transaction: 201 with them, or 409 if a key is taken |
  | `PUT /orders/5` | adds or replaces the row |
  | `PATCH /orders/5` | changes the fields the body gives, or 404 |
  | `DELETE /orders/5` | removes the row: 204, or 404 |

  A row that does not fit the schema gets 422, and a body whose key differs from
  the path's gets 400.

  - A field in the query of `GET /orders` is converted to its type, as a body's are,
    so `?qty=6` gives the rows whose `qty` is `6` or `6.0`. Several fields give the
    rows that have all of them, by an index where one fits.
  - `Prefer: count=exact` on `GET /orders` adds `Content-Range`, as a model's pages
    do.
  - `Prefer: return=minimal` leaves the rows out of a write's response, and
    `return=headers-only` does too. `return=representation` makes `DELETE` send the
    row it removed. A row that `POST` adds is at its `Location`.
  - `Prefer: tx=rollback` answers a write as if it were made, and undoes it.
  - Each row has an `ETag` that changes whenever the row does. `GET` with
    `If-None-Match` gets 304 if the row is unchanged, and `PUT`, `PATCH` or `DELETE`
    with `If-Match` gets 412 if it has changed.
  - `Preference-Applied` lists the preferences that a response honours.
- Each write is a commit of its own. `shop:transaction(function() ... end)` makes the
  writes of the function one commit, across tables, and undoes them all if it fails.
  `shop:transaction(fn, { tag = "checkout" })` names the commit in the log.
- A commit is in the store's log before the write returns, and `{ sync = "commit" }`,
  the default, waits for the disk too. While hawk serves, the commits of requests
  that arrive together share one wait, and no response is sent before the commits
  made for it are on the disk. With `{ sync = "none" }`, the system writes it
  when it will, so a crash of the machine can lose the last commits. A program that
  stops part way loses no commit either way: the log is replayed when the store is
  next opened.
- The log is a directory of segments, `log/` in the store. A checkpoint writes the
  changed pages, on a thread of its own while commits go on, and the log keeps the
  records it holds for as long as `keep` says:

  ```lua
  local shop = store("data/shop", { keep = "30d", segment = "64MB" })
  ```

  - `keep` is how long records are kept once a checkpoint holds them, e.g. `"30d"`,
    `"12h"` or `"1w 2d"`. Without it, a checkpoint removes every segment it holds.
    With it, each change also holds the row it replaced.
  - `segment` closes a segment once it holds that much, e.g. `"64MB"`, the default,
    or once it is that old, e.g. `"1d"`. Segments are removed whole, so the log keeps
    `keep` and at most one segment more. With a size, a segment is also closed once
    its first record is older than `keep`.
  - `checkpoint` is how much log begins a checkpoint, e.g. `"1GB"`, from `"64MB"`, the
    default. More writes changed pages less often, and leaves more for an open after a
    crash to replay: up to twice it.
  - A commit logs one change for each row it touched, from the row it found to the
    row it left. A row it added and removed again is not logged.
  - Each commit has a time, which is never before the last commit's. A clock set
    back makes commits take the last commit's time until it catches up, and warns.
    A store whose last commit is more than an hour ahead of the clock does not open,
    as a clock set far ahead and then corrected would pin commits to that time.
    `{ clock = { ahead = "1d" } }` allows more, and `{ clock = { ahead = "any" } }`
    opens it whatever the clock says.
- `shop:log()` reads the log as a stream of changes, one row for each row a commit
  changed:

  ```lua
  shop:log { from = "2026-12-01T00:00:00Z", tables = { "orders" } }
    :where |op == "update" and after.status == "closed"|
    :write()
  -- {"lsn":5,"at":"2026-12-17T10:04:11.203Z","tag":"close","table":"orders","op":"update",
  --  "key":{"id":1},"before":{"id":1,"status":"open"},"after":{"id":1,"status":"closed"}}
  ```

  - `op` is `insert`, `update` or `delete`. `before` is the row a change replaced,
    which the log holds when the store has `keep`, and `after` the row it left.
  - A declaration that changes a table's schema gives `op = "schema"`, whose
    `before` and `after` are the schemas, as `{ fields = { { name = "qty", kind =
    "integer", min = 1 }, ... }, key = { "id" } }`. `before` is null for a table's
    first. A migration gives `op = "migrate"`, then each row it converted as an
    `insert`. `upgrade()` gives a `delete` from the version upgraded and an
    `insert` into the next for each row, then `op = "drop"` for the version upgraded,
    whose `before` is its schema.
  - `from` and `to` are each an LSN or a time, and both are included. Without them,
    the stream starts with the first record the log holds and ends with the last
    commit as the stream runs. A `from` before the first record fails, e.g. `log: the
    log starts at LSN 7, at ...`, as the log no longer holds what came before.
  - `tables` keeps the changes to those tables.
  - A segment the log closes is compressed with zstd, as `<first LSN>.hlog`, which
    is about a tenth of its size. `hawk` reads both forms.
  - `shop:lsn()` is the LSN of the last commit, which a reader can note and give as
    `from` next time.
- `t:at(lsn)` and `t:at("2026-12-01T09:00:00Z")` give the rows of `t` as they were
  after every commit up to that LSN, or up to that time, as a stream. They apply the
  log backwards from the table as it is, so they reach as far back as the log does,
  and need the store to keep the rows changes replaced, with `keep`. The further back,
  the more of the log they read.
- `shop:on_commit(fn)` calls `fn` with each later commit that changes a row, once the
  write that made it returns. The commit has stood by then, so `fn` cannot undo it,
  and a commit `fn` makes does not reach `fn` again:

  ```lua
  shop:on_commit(function(tx)
    for change in tx:changes { table = "orders" } do
      if change.op == "update" and change.after.status == "closed" then
        notify(change.after)
      end
    end
  end)
  ```

  `tx` has `lsn`, `at`, `tag` and `changes`, which gives the changes of every table,
  or of one with `{ table = name }`. A change has `table`, `op`, `key`, `before` and
  `after`, as `shop:log()` gives them. In a store that keeps its log, the rows added to
  a column table are inserts, and those deleted from a keyed one are deletes. Rows
  that `t:drop()` removes are not given, as a drop keeps the store's own history.

  `tx:rows { table = name }` gives the commit's changes to one table as a stream of
  ledger rows: the table's fields, then `sign`. An insert is its new row with
  `sign = 1`, a delete its old row with `sign = -1`, and an update both, old first.
  So a sum of `x * sign` over every commit is the sum of `x` over the table, and a
  total can be kept from the changes alone:

  ```lua
  local totals = {}
  shop:on_commit(function(tx)
    tx:rows { table = "orders" }:each(function(row)
      totals[row.customer] = (totals[row.customer] or 0) + row.qty * row.price * row.sign
    end)
  end)
  ```

  A commit that migrates the table fails `rows`, as a migration logs the rows again as
  inserts, with no deletes of the rows it replaced.
- `shop:reader(name)` is a named reader, whose position, the LSN it has handled, the
  store keeps. `reader:follow(fn)` gives `fn` each transaction after the position,
  then each later commit, as `on_commit` does, so a program that stops and starts
  again carries on where it stopped. After a crash, the transactions since the
  position was last logged come again, so `fn` must be idempotent, e.g. by upserting
  by key. `reader:lsn()` is the position, and `reader:seek(lsn)` moves it.
  - A reader needs the store to keep its log, with `keep`. A reader whose position is
    older than the log fails with where the log starts, and starts again from a base
    and `seek()`.
  - `reader:follow(fn, { into = olap })` gives each transaction once. `fn` runs inside
    a transaction of `olap`, which keeps the reader's position in the same commit, so
    a crash between the two stores neither loses a transaction nor gives one twice.
    The position is `olap`'s, not the source's, and names the source, so it cannot be
    taken for another store's.
  - `tables = { "orders" }` gives a follower with `into` and no position yet a base
    first: every row of those tables as an insert, as of one commit, whose LSN the
    transaction has. Then come the commits after it, so one function both loads the
    tables and keeps up with them:

    ```lua
    local olap = store("olap")
    local totals = olap:table("totals", schema({ sku = types.text, qty = types.integer }, { key = "sku" }))
    shop:reader("olap"):follow(function(tx)
      tx:rows { table = "orders" }:each(function(row)
        local was = totals:get(row.sku) or { qty = 0 }
        totals:upsert { sku = row.sku, qty = was.qty + row.qty * row.sign }
      end)
    end, { into = olap, tables = { "orders" } })
    ```

    A remote store's reader takes the same options, and its server makes the base.
    The base is one transaction, held whole in memory.
  - `olap:positions()` lists what the followers with `{ into = olap }` have applied:
    each has the `reader`, the id of the `store` it follows, the `lsn` of the last
    transaction it applied, and the time `at` which that was committed.
- `star(olap, { name, from, fact, dimensions })` keeps a star schema in `olap` from the
  tables of `from`, by a follower with `into = olap` named `star:NAME`:

  ```lua
  sales = star(olap, {
    name = "sales",
    from = shop,
    fact = {
      table = "order_lines",
      order = "at",
      keys = { customer = "customer_id", day = |date(at)| },
      measures = { qty = sum("qty"), amount = sum(|qty * price|), lines = count() },
    },
    dimensions = {
      customer = { table = "customers", key = "id", columns = { "name", "city" } },
      day = { calendar = { from = "2020-01-01", to = "2030-12-31" } },
    },
  })
  ```

  - The fact is a keyed column table named as the star, with a row for each row of the
    source table, by its key. It holds the key, the `order` field, each key of the fact,
    named as its dimension, and the value each measure aggregates, named as the measure.
  - A key of the fact is a field of the source or a function of its row. A measure is a
    plain aggregate of the source's fields or of a function of its row, and `count()`
    holds no value.
  - A dimension is a keyed table named `NAME_DIMENSION`, e.g. `sales_customer`, with the
    key of its source table and the `columns` chosen, which each commit upserts. A `calendar` has a row for each
    date from `from` to `to`, by `date`, with `year`, `quarter`, `month`, `day` and
    `weekday`, from 1 for Monday.
  - With `history = true`, a dimension keeps each version of a source row. It is a
    column table keyed by the key and `version`, from 1, with `valid_from` and
    `valid_to`. The first version of a key is valid from the beginning of time, null,
    so the facts before it take it too, and the current one until null. A commit that
    changes one of the chosen `columns` closes the current version at the commit's
    time and starts the next; a change to other fields makes none. A delete closes the
    version, and the key's return starts another. A fact takes the version valid at its
    `order`, which has to be a timestamp. `sales_product_current` holds each key's last
    version. A migration of the source starts the versions again from 1.
  - `star()` checks the definition against the source's tables, which need not be
    declared, before it declares anything: that each table and field is there, that
    each key of the fact names a dimension and each dimension has a key, and that a
    dimension's key is its table's.
  - The follower's first transaction is the base of the tables, and then each commit's
    changes are applied once, through crashes. A migration of a source table empties
    what is kept from it, and the rows that follow the migration fill it again.
  - `sales:rows()` is the fact with each dimension's columns, named `DIMENSION_COLUMN`,
    e.g. `customer_city`. The source's keys are kept, not replaced, so a fact whose
    dimension row has not come has nulls for its columns until it comes, and nothing is
    rewritten then. `sales.facts` is the fact's table, and `sales.dimensions.customer`
    a dimension's. `sales:rows { "customer" }` joins only the dimensions listed.
  - `sales:query { rows = { "customer.city" }, columns = { "day.year" }, measures = { "amount" } }`
    gives the measures for each tuple of the levels, as a stream with a column for each
    level, by its name, and each measure, sorted by the levels. A level is a column of a
    dimension, or a dimension's name for the fact's key. `where = { ["day.year"] = 2026 }`
    keeps the facts whose level has that value, or one of a list of them. A fact whose
    dimension lacks its row is under the level's null member, the unknown one. A query
    joins only the dimensions it names, and reads the fact whole.
  - `api:xmla("/xmla", { sales })` serves the star to Excel, Tableau and other OLAP
    clients; see [Serving](serving.md).
- `store(dir, { keep = "30d", archive = fn })` gives `fn` each segment of the log once
  it closes, and `keep` then drops the segment only once `fn` has taken it. Hawk never
  deletes from an archive: what to keep there is yours to decide.

  ```lua
  store("data", { keep = "7d", archive = archive.to("/backups/shop/{yyyy}/{mm}") })
  store("data", { keep = "0s", archive = function(segment)
    archive.to("/backups/shop")(segment)
    print("archived LSN " .. segment.first .. " to " .. segment.last)
  end })
  ```

  - A segment has `path`, `store`, `first` and `last` (LSNs), `first_time`,
    `last_time`, `size`, and `name`, e.g.
    `7f3a…-00000000000000001042-20261217T100411Z.hlog`.
  - `archive.to(dir)` copies a segment into `dir` under its `name`. `{yyyy}`, `{mm}`
    and `{dd}` in `dir` are the date of its first record, and `{store}` is the
    store's id. `dir` may be an S3 url, e.g. `archive.to("s3://acme-backups/{store}")`;
    see Object stores below.
  - `fn` runs after a write returns, not within it. If it fails, hawk warns, keeps the
    segment, and offers it again after the next write, so a failed copy never loses a
    segment. `shop:archive()` closes the open segment and archives every segment now.
- `logs(sources)` reads archived segments without the store. A source is a file or a
  directory, which is read with every directory under it, or an S3 url, which is read
  with every key under it. `logs(sources, shop)` adds the store's own log.

  ```lua
  local past = logs { "/backups/shop", "/mnt/old" }
  print(past:describe())
  -- store 7f3a…
  --   logs  LSN 1 – 9 000   2026-01-01 00:00:00 – 2026-02-03 10:00:00   140 segments, from the store's start
  --   gap   LSN 9 001 – 12 000   2026-02-03 10:00:00 – 2026-02-05 08:00:00
  --   logs  LSN 12 001 – 40 000   ...
  past:at("2026-02-01"):table("orders"):write()       -- the table then
  past:history("orders"):write()                      -- every version of every row
  past:log { from = 9000, tables = { "orders" } }     -- the changes, as shop:log() gives them
  ```

  - `past:history(name)` gives each version of each row, with `valid_from`, when it
    was written, and `valid_to`, when it was replaced or deleted, or null. The table
    at time `t` is `where(|r| r.valid_from <= t and (r.valid_to == nil or t < r.valid_to))`.
  - `at()` and `history()` replay from the latest base before where they go, or from
    LSN 1 when there is none. A read that crosses a gap fails, naming the LSNs
    missing.
  - `past:needed { from = "2026-06-01" }` gives `{ needed = where, unneeded = where }`:
    the base and segments that a replay to any time from then on needs, and the rest,
    which you may delete. Each is a path, or a url when it is in an object store.
    `archive.remove(where)` removes one, local or not.
- `shop:base(dir)` writes a base, every declared table as it is now, into `dir` and
  gives its path, e.g. `dir/7f3a…-00000000000000001042-20261217T100411Z.base`. A base
  is a directory of `base.json` and a Parquet file of each table in key order, which
  DuckDB, pandas and `hawk` read as they are. A store in memory writes one too.
  `store(dir, { bases = { every = "30d", to = "/backups/bases" } })` writes one on a
  schedule. `dir` takes the placeholders that `archive.to()` does, with the time of the
  store's last commit, and may be an S3 url. A base in S3 is written to the local disk
  first, then put a file at a time with `base.json` last, so a base with `base.json`
  is whole.
- Object stores: `archive.to()`, `logs()`, `shop:base()` and `bases.to` take an
  `s3://bucket/prefix` url. The credentials, region and endpoint come from the
  environment, as the AWS tools read them: `AWS_ACCESS_KEY_ID`,
  `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION`, and `AWS_ENDPOINT` with
  `AWS_ALLOW_HTTP=true` for a local S3 such as SeaweedFS. A `file:///path` url goes
  through the same code to a local directory. `logs()` fetches a compressed segment's
  header and footer to describe it, and the rest only when a read needs it.
- `shop:schedule(name, when, fn)` runs `fn` whenever `when` is due: an interval such as
  `"1d"`, or a cron expression in UTC such as `"0 2 1 * *"`, 02:00 on the first of each
  month. The store keeps when it last ran, so a program that starts again does not
  run it again too soon.
  - Schedules are checked when they are made, after each write, and every second
    while the program serves. They do not keep a program running: run one that
    serves, or run a script from cron, which works as well.
  - An interval that is overdue runs at once. A cron run that was due over a minute
    ago, as while no program had the store open, is skipped, and the schedule runs at
    its next time. `{ catch_up = true }` runs it once instead.
- A table can be larger than memory. Its rows are kept in pages, and pages that have
  not changed since they were written share `--memory` with snapshots. Changed pages
  wait in memory for the next checkpoint, up to an eighth of `--memory` or 1 GB.
