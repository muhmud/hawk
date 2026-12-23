# Serving

A program that calls `serve()` or `every()` stays up once it has run, and answers
HTTP requests and runs timers until Ctrl-C or SIGTERM:

```lua
local orders = source "orders.csv"
local api = serve "http://:8080"
api:get("/orders", function(req) return orders end)
api:get("/orders/{customer}", function(req)
  return orders:where(|customer == req.params.customer|)
end)
api:post("/orders", function(req)
  req:rows():write("incoming.csv")
  return response { status = 201, body = "saved" }
end)
every("5m", function() orders:select { n = count() }:write("count.json") end)
```

The program answers one request at a time. `workers(4)` has four copies of it answer, each on
a thread of its own; see [Parts and workers](parts.md).

- `serve "http://:8080"` listens on this machine alone (`127.0.0.1`),
  `http://0.0.0.0:8080` on every interface, and port 0 on any free port. hawk prints
  where it serves on standard error. NOTE: a server has no authentication, so serve on
  every interface only behind something that has.
  `serve()` with an address already served gives that server, unless the port is 0.
- `serve("http://:8080", { cors = { "https://app.example" } })` lets pages from
  those origins read the server's responses, and `{ cors = "*" }` lets any page.
  hawk answers a browser's preflight `OPTIONS` with the methods of the path.
- `:get`, `:post`, `:put`, `:patch` and `:delete` add a route and give the server
  back, so calls can be chained. `{name}` in a path matches one segment, which the
  handler finds in `req.params`. A route of a method and path already served
  replaces the one before.
- `api:stop()` stops the server and frees its address.
- `req` has `method`, `path`, `params`, `query`, `headers` (names in lower case) and
  `body`, the text of the body. `req:rows()` reads the body as rows, in the format
  its `Content-Type` gives or the one `format` chooses; it takes the options of
  `source()`, and `schema`; see [Schemas](schemas.md). Params and query values are read
  as `-v` reads them, so `5` is a number.
- A handler answers with what it returns:
  - A stream is sent as a JSON array, or as NDJSON, CSV, TSV or Parquet when the
    `Accept` header asks for `application/x-ndjson`, `text/csv`,
    `text/tab-separated-values` or `application/vnd.apache.parquet`. An `Accept`
    that names none of them gets 406. Rows are sent as they are made.
  - A table is sent as JSON, and text as plain text. `nil` gives 204.
  - `response { status = 404, headers = { ... }, body = ... }` sets the status and
    headers, with a body that is any of the above. Each option is optional, and the
    status is 200 unless given.
- `api:crud("/orders", orders)` serves the rows of a store's table; see
  [Stores](stores.md).
- `api:openapi("/openapi.json", { title = "shop", version = "1" })` serves an
  OpenAPI 3.1 document of the server's routes. It describes the rows of each crud
  table by its schema.
- `api:docs("/docs")` serves a page that lists the routes of the server's OpenAPI
  document and sends requests to them, using [Scalar](https://scalar.com). The
  browser loads Scalar from jsDelivr, or from the URL that `{ script = ... }` gives,
  e.g. a copy that the server serves itself. The page sends nothing to Scalar's
  services. Call `api:openapi()` first.
- `api:console("/console")` serves a page that runs queries of the server's model,
  shows the first rows of each of its streams, and keeps a history of the queries
  run. A server with more than one model names one, as in `{ model = "/data" }`.
  Call `api:model()` first.
- `api:model("/data", { orders = orders, customers = customers })` lets clients
  query streams with hawk itself. `POST /data` runs the body as a program that sees
  the model's streams by name, and answers with what it returns, as a handler's
  answer is sent:

  ```sh
  curl localhost:8080/data -d 'orders:where |qty > 5|:sort { desc "qty" }:head(10)'
  curl localhost:8080/data -H 'Accept: text/csv' \
    -d 'orders:select { "customer", total = sum("qty") }'
  ```

  - A query sees its streams, `from()`, hawk's functions for values, text,
    aggregates and windows, and the parts of Lua's library that have no effect:
    `string`, `math`, `table`, `utf8`, and `os.time`, `os.date`, `os.clock` and
    `os.difftime`. It cannot read files, see the program's other globals, or call
    `write()`, `snapshot()` or `threads()`.
  - The options `timeout` (`"30s"` unless given), `memory` (the most Lua may use for a
    query, `"256M"` unless given) and `limit` (the most rows an answer has) bound a
    query. A query that breaks one, or fails, gets 400 with the reason. `memory`
    counts what Lua holds, not the rows hawk sorts or groups.
  - `GET /data/orders?limit=10&offset=20` pages a stream of the model. It takes no
    other parameter. `Prefer: count=exact` adds the rows of the stream, counted, as
    in `Content-Range: 20-29/1000`.
- `api:mcp("/mcp", { orders = orders })` lets an AI assistant query streams over the
  Model Context Protocol (MCP), with the Streamable HTTP transport. It offers two
  tools: `streams`, which lists the streams and their columns, and `query`, which runs
  a query as `api:model()` does and answers with its rows as JSON. A query is
  sandboxed and bounded by the same options as a model's. An answer has at most
  `limit` rows, or 100 if the options set none. To use it from Claude Code:

  ```sh
  claude mcp add --transport http hawk http://localhost:8080/mcp
  ```

  - A request from a web page, which has an `Origin` header, gets 403 unless the page
    is on this machine (`localhost`, `127.0.0.1` or `[::1]`) or the server's `cors`
    allows its origin. This keeps a page on another site from reaching a local server.
    Clients that are not browsers send no `Origin`, and are answered.
  - `mcp({ orders = orders })` serves the same tools over standard input and output,
    MCP's stdio transport, so an assistant can start hawk itself, with no port:

    ```sh
    claude mcp add shop -- hawk -f shop.lua
    ```

    Each line in is a message and each line out a reply. From `mcp()` on, what the
    program writes to standard output goes to standard error, and so do the log lines.
    NOTE: a program writes nothing to standard output before it calls `mcp()`, unless
    it is run by `hawk mcp -f`. hawk ends when standard input does.
- `api:xmla("/xmla", { sales }, { catalog = "shop" })` serves stars (see
  [Stores](stores.md)) over XMLA, the SOAP protocol of OLAP clients such as Excel's
  pivot tables and Tableau. In Excel, connect with Data, Get Data, From Database, From
  Analysis Services, and give `http://HOST:8080/xmla` as the server.
  - Each star is a cube in the catalog, which is `hawk` unless `catalog` names another.
    The key and each column of a dimension are a hierarchy of two levels, `(All)` and
    its values, e.g. `[customer].[city]` with the members `[customer].[city].[All]` and
    `[customer].[city].&[leeds]`. A calendar is a time dimension. The measures are the
    star's, but for `percentile()`, `collect()` and `string_agg()`, which are refused.
  - Facts whose dimension lacks their row are under the member `Unknown`, which an
    axis shows only where it has a value.
  - The MDX that pivot tables send is understood: `SELECT` with `NON EMPTY` and
    `DIMENSION PROPERTIES`, subselects, `WHERE`, `CELL PROPERTIES`, and the functions
    `Hierarchize`, `DrilldownLevel`, `DrilldownMember`, `DrillupLevel`,
    `DrillupMember`, `CrossJoin` or `*`, `Except`, `Union`, `Distinct`, `Head`,
    `Tail` and `AddCalculatedMembers`, with `.Members`, `.AllMembers`, `.Children`,
    `.Parent` and `.Siblings`. Another function, or `WITH`, is refused with a SOAP
    fault that names it.
  - A query reads the facts, with the dimensions it names, once. A session's id is
    sent back, and no state is kept for it.
- `hawk mcp` lets an AI assistant use hawk over files, with no program and no port:

  ```sh
  claude mcp add -s user hawk -- hawk mcp
  ```

  It offers two tools. `run` runs a program over files as `hawk PROGRAM FILES...`
  does, e.g. `{ "program": "where |qty > 5| { \"customer\" }", "files":
  ["orders.csv"] }`, and gives what it writes: CSV unless `output` asks for `tsv`,
  `json` or `text`. `describe` gives a file's format, its columns and its first rows,
  or the names and types nested in them if they are over 32 KB.
  - Files are read only in the root and the folders below it, and paths are relative
    to it. The root is `--root`, or else the folder the assistant starts hawk in,
    which for Claude Code is the session's project. With no `--root`, `/` and the
    home folder are refused, as an assistant started in either would reach every
    project and key.
  - A file or folder whose name starts with `.`, such as `.env`, `.ssh` or `.git`,
    is refused unless `--hidden` is given, and so is a link that leads to one.
  - A link that leads out of the root, a socket and standard input are refused.
    Files are written only with `--write`.
  - A call runs in a Lua state of its own, without `store`, `serve`, `env`, `exit`,
    or Lua's `io`, `load` and `require`, and with a model's time and memory limits.
  - An answer is cut at 32 KB, or at the `bytes` the call gives, and says so, so
    that one call cannot flood the assistant's context.
  - `hawk mcp -f shop.lua` runs `shop.lua` first, whose `mcp()` adds a model's
    `streams` and `query` to the tools. Its standard output goes to standard error
    from the start, and it reads files in the root alone too.

- A body that does not fit the schema given to `req:rows { schema = ... }` gets 422,
  before the handler goes on, with each problem in `details`, e.g.
  `{"field":"qty","message":"is below 1","row":2}`.
- An error is answered as JSON, e.g.
  `{"code":"not_found","message":"no route matches the path","details":null,"hint":null}`.
  The code follows the status: `bad_request` (400), `not_found` (404),
  `method_not_allowed` (405), `not_acceptable` (406), `too_large` (413), `invalid` (422),
  `unavailable` (503) and `failed` (500).
- A handler that fails gets 500, and its error and traceback go to standard error. A
  path with no route gets 404, and one whose route takes other methods gets 405.
- `every("5m", f)` runs `f` every five minutes; `ms`, `s`, `h` and `d` work too, and
  a number is seconds. A run that would start while the one before is still going is
  left out. `every()` gives a timer, and `timer:stop()` ends it.
- Outputs that a handler or timer registers with `write()` run when it ends.
- Handlers and timers run one at a time, on the thread that runs the program, so a
  slow one holds up the rest. [SQL](sql.md) that only reads goes on meanwhile, for the tables
  named there, and so do `get()` and the programs of [other hawks](#other-hawks):
  - A program does where every table of the store is one that SQL reads so. Column
    tables are read so too.
  - A program that turns out to write, or that fails, is run again on the program's thread.
- A server keeps one client from holding up the others:
  - A request body is read whole, up to 64 MB. Larger is 413.
  - The bodies being read or waiting for a handler are held to 256 MB in all; a
    request past that gets 503.
  - At most 1,024 connections are served at once; more wait to be taken.
  - A client that takes over 30 seconds to send its headers, or the next part of its
    body, or to take the next part of a response, is cut off.
- Each request is logged on standard error with its query string, e.g.
  `2026-12-15T14:02:11Z GET /data/orders?limit=10 200 12ms 3.4KB`.
- The first Ctrl-C or SIGTERM stops taking requests, which then get 503, lets those
  in flight finish, and exits. A second exits at once.
- The full-screen REPL serves between entries, so a route can be tried with curl,
  changed at the prompt, and tried again. A request that comes while an entry runs
  waits for it. The footer counts the requests answered and failed, and `.log`
  shows the last 1,000 lines logged. The REPL that reads lines does not serve.

## Other hawks

For clients of PostgreSQL, see [Serving SQL](sql.md).

A store can be served to other hawks over a protocol of hawk's own, which is binary and
keeps one connection open:

```lua
local shop = store "data/shop"
local orders = shop:table("orders", schema({ ... }, { key = "id" }))
serve("hawk://:7070", { token = env.TOKEN }):store("shop", shop)
```

Another hawk on the machine then uses the store as it does one of its own:

```lua
local shop   = connect("hawk://:7070/shop", { token = env.TOKEN })
local orders = shop:table("orders")
orders:get(5)
orders:upsert { id = 5, customer = "ann", qty = 3 }

local least = 5
shop:transaction(function(who)
  orders:update { id = 5, qty = least }
  return orders:rows():where(|customer == who and qty >= least|)
end, "ann")
```

- NOTE: the protocol is not encrypted yet, so both ends refuse an address that is not
  this machine's own. Reach another machine through a tunnel, e.g.
  `ssh -L 7070:localhost:7070 db`.
- `server:store(name, shop, { timeout = "5s", memory = "64MB" })` offers a store, with
  limits on each program a peer runs. Left out, they are 30 seconds and 256 MB. A peer
  may read and write every table of rows that the program has declared. A function that
  `shop:run()` runs sees its tables in columns too.
- `token`, if it is given, has to be the same on both sides.
- `connect()` takes `timeout`, how long to wait for each reply, or for more of one that has
  begun, which is a minute if it is left out. A request that times out is cancelled, unless it had already run. A
  connection that breaks fails the requests sent on it, and the next one connects again.
- A remote table has `get`, `insert`, `upsert`, `update` and `delete` by key, with a row or
  a key as a table of the store takes them. `insert` and `upsert` also take a list of rows
  or a stream, which they write in one transaction.
- `orders:rows()` is a stream of the table whose steps run on the server, so that only the
  rows they give are sent:

  ```lua
  orders:rows():where(|customer == who and qty >= least|):select { "id", "qty" }:write()
  ```

  - It takes the steps that a stream does, and runs when its rows are needed: when it is
    written, read by `each()` or `reduce()`, or given to a stream of your program, as in
    `source("new.csv"):join(orders:rows(), "id")`. Each use runs it again, and
    `snapshot()` holds its rows here.
  - A function in a step is sent as `shop:run()` sends one, with the same limits on what
    it reads. An error in a step is found when the stream runs.
  - The other stream of a `join`, `merge`, `concat`, `union`, `intersect` or `except` has to
    be of the same server. For one of your program, use `snapshot()` and join here.
- `shop:run(function, ...)` runs the function on the server as one transaction that only
  reads, and gives what the function returns. A write in it fails. A stream comes back as a
  stream of your program, whose rows are held here, and written to files past `--memory`.
- `shop:transaction(function, ...)` does the same, but the function may write. It is undone
  if it fails. The rest of what is said of `run()` here holds for it too.
  - The function's text is sent with the values of the locals it reads. A local that
    holds a remote table, as `orders` does above, is the table itself on the server.
  - It cannot read a local that a function assigns, or that holds a table or a function.
    Give those as arguments, where a table is copied. A global is not sent.
  - It sees the store's tables by name, and otherwise what a model's query sees: no
    files, network or process.
- `shop:run("orders:get(...)", 5)` runs text, whose arguments are `...`, as
  `shop:transaction()` does.
- `shop:reader(name)` is a named reader of the server's log, whose position the server's
  store keeps. It needs a store that keeps its log, with `keep`.

  ```lua
  local shop = connect("hawk://:7070/shop", { token = env.TOKEN })
  shop:reader("billing"):follow(function(tx)
    for change in tx:changes { table = "orders" } do
      if change.op == "insert" then bill(change.after) end
    end
  end)
  ```

  - `follow(fn)` gives `fn` each transaction after the position, then each new one as it is
    committed, as `follow()` of a [store's own reader](stores.md) does. It returns a follower
    at once, and the program goes on until Ctrl-C. `follower:stop()` ends it.
  - `follow(fn, { live = false })` stops at the last commit there is, and returns. Run from
    cron, it handles what is new since the last run.
  - A connection that is lost is made again, and the reader goes on from where it was. A
    transaction whose `fn` fails is given to it again after a wait, and those after it wait
    too. After 10 failures in a row it stops, or as many as `{ tries = 3 }` says, and the
    position stays before that transaction. So each is handled at least once, in order, and `fn` must be safe to repeat, e.g. by
    upserting by key.
  - `follower:status()` is a table of its `state`, which is `"following"`, `"reconnecting"`,
    `"retrying"` or `"stopped"`, the `lsn` it has handled, its `lag` behind the server in
    commits, its `failures` in a row, and the last `error`. On the server, `shop:readers()`
    lists each reader with its `name`, `lsn`, `lag` and whether it is `following` now.
  - If a follower fails for good and the program has nothing else to stay up for, hawk exits
    with an error.
  - It ends, and says so, if the server no longer has the log from its position on, if the
    address now serves another store, or if another program follows as the same reader.
  - NOTE: a `fn` that writes to the store it follows is given its own commits too.
  - `reader:lsn()` is the position, and `reader:seek(lsn)` moves it.
- The text of a program is sent once for each connection and compiled once by the server,
  so pass what changes as an argument or a local, and not in the text.
- `shop:pipelined()` is the store over the same connection, with methods that do not wait:

  ```lua
  local later = shop:pipelined()
  local rows  = later:table("orders")
  for _, row in ipairs(changed) do rows:update(row) end
  later:wait()                        -- fails if any of them did

  local first, second = rows:get(1), rows:get(2)
  print(first:wait().qty, second:wait().qty)
  ```

  - Each method gives a reply to come, whose `wait()` gives what the method would have
    given, or fails as it would. `cancel()` asks the server to stop the request.
  - `later:wait()` waits for them all, and fails with the first failure that no other
    `wait()` gave.
  - The server runs them in the order they are sent, each as its own transaction. One that
    fails does not stop the next.
  - At most 63 are sent ahead of their replies. The next waits for one to come.
  - NOTE: replies are read while something waits. The server drops a peer that leaves more
    than a few MB of them unread for 30 seconds. The rows of large streams do not count, as
    the server sends them only as they are read.
- A request is at most 64 MB, and so are the values of a reply. The rows of a stream may
  take as much as the `memory` of `server:store()`.
- `connect(url, { compress = true })` has the server compress the rows it sends, which pays
  over a network and not on one machine.
- `mirror(url, dir)` keeps a copy of a served store; see [Mirrors](mirrors.md).
