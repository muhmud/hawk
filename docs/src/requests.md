# Requests over HTTP

`connect()` with an `http://` or `https://` address gives an object like the one
[`serve()`](serving.md) does, whose methods send requests:

```lua
local api = connect("https://api.example.com/v1", { token = env.API_TOKEN, timeout = "10s" })

api:get("/orders", { query = { since = "2026-12-01" } })
  :rows()
  :where |total > 100|
  :write "orders.parquet"
```

- `api:get`, `:post`, `:put`, `:patch`, `:delete` and `:head` take a path below the address,
  and options:
  - `query` is a table of parameters. A list gives its name once for each value.
  - `headers` is a table, whose names take the place of those given to `connect()`.
  - `body` is text, a table, which is sent as JSON, or a stream. A stream is sent as a JSON
    array, or in the format that the `content-type` header names: NDJSON, CSV, TSV or Parquet.
  - `timeout` is how long to wait for the whole response, in place of that of `connect()`,
    which is a minute if it is left out.
- `connect()` takes `headers` for every request, and `token`, which is sent as
  `Authorization: Bearer ...`. They go to the address's own host and no other, also where it
  redirects.
- A response is a table:
  - `status` is the number, and `ok` is whether it is from 200 to 299.
  - `headers` has their names in lower case, and `body` is the text.
  - `links` has the addresses of the `Link` header by their relation, e.g. `links.next`.
  - `url` is where it is from, after redirects.
  - `res:rows()` reads the body as rows, in the format that its `Content-Type` gives or the one
    `format` chooses. It takes the options of `source()`, and `schema`; see
    [Schemas](schemas.md). It fails, with the start of the body, unless `ok` is true.
- A request that gets no response is an error. One whose status is not a success is a response.
- A response is held whole in memory. The program waits for it, and so do the requests of a
  program that serves.

## Pages

Where each response has a `Link` to the next:

```lua
local page = api:get("/orders")
while page do
  orders:upsert(page:rows())
  page = page.links.next and api:get(page.links.next)
end
```

Where the body has a cursor beside its rows:

```lua
local cursor
repeat
  local page = api:get("/orders", { query = { cursor = cursor, limit = 500 } })
  orders:upsert(page:rows { rows = "data" })
  cursor = json.decode(page.body).next_cursor
until not cursor
```

Run it from `every()` to keep a store up to date:

```lua
every("5m", pull)
```
