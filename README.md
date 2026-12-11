# hawk

An awk-like tool for processing data with a short Lua program. It reads and
writes CSV and JSON; XML is planned.

```sh
hawk '{ "customer", "qty" }' orders.csv                 # select columns
hawk 'where "qty > 1" { "customer" }' orders.csv        # filter, then select
hawk -H '{ 2 }' data.csv                                # no header row: by position
hawk 'where "customer.country == [[UK]]"' orders.json   # nested JSON
hawk -o csv '{ "id", "customer.name" }' orders.json     # JSON in, CSV out
hawk -f report.lua                                      # a full program
```

## Programs

A program is Lua. `input` is the stream of rows from the files on the command line,
or from standard input. `where`, `select` and `write` act on `input` when called on
their own.

```lua
local orders = source("orders.csv")

local big = orders:where(function(r) return r.qty * r.price > 100 end)

big:write("big.csv")
big:select { "id", who = "customer", total = function(r) return r.qty * r.price end }:write()
```

- `where` takes a function of the row, or a string holding a Lua expression in which
  column names are variables: `where "qty > 1"`. The row is `r`, so a column can also
  be read by position: `where "r[3] > 1"`.
- `select` takes a table. A string is a column name and a number is a 1-based
  position. `name = "column"` renames, and `name = function(r) ... end` computes.
  Named columns come after listed ones, in alphabetical order. To fix the order,
  list one-entry tables: `{ { id = 1 }, { total = f } }`.
- Calling a stream with a table is a `select`: `where "qty > 1" { "customer" }`.
- `write(path)` writes a stream to a file, and `write()` to standard output. A
  program that is a single expression has its result written to standard output; a
  table result is a `select` on `input`.
- `write(path, { format = "json" })` chooses the format. Without it, the format is
  that of the file's extension, and failing that the format of the stream's source.
- `source(path, { format = "csv", header = false, columns = { "id", "customer" } })`
  opens another file. All options are optional.

## Formats

The format of a file comes from its extension: `.csv`, or `.json`, `.jsonl` and
`.ndjson`. Anything else is CSV. Standard input is JSON if it starts with `{` or `[`.
`-i` sets the input format and `-o` the format of standard output, which is otherwise
the format of the input.

**CSV.** An empty field reads as `nil`. Numbers are recognised when a program reads a
field, and when a field is written as JSON, so `007` becomes `7`. A field that is only
passed through to CSV is written back unchanged.

**JSON.** An input holds any number of documents, each on one line or spanning many.
A document is a row. A document that is an array of objects or arrays is read one
element at a time, each a row. Rows nested deeper are named with
`source("data.json", { rows = "data.orders" })`. Output is one row per line.

Nested values are Lua tables, with arrays starting at 1:

```lua
where "customer.country == 'UK' and items[2].qty > 1"
where(function(r) return #r.items > 3 end)
select { "id", "customer.country", last = "items[-1].sku" }
select { id = "id", size = function(r) return { w = r.width, h = r.height } end }
```

- A string in `select` may be a path. Its column is named after the last key, so
  `"customer.country"` gives `country`. A key that matches the whole string wins.
- A row that is an array is read by position: `r[1]`.
- A computed column may return a table. One with the keys `1..n` is written as an
  array, and any other as an object with its keys in alphabetical order.
- A JSON `null` reads as `nil`.
- Written as CSV, the columns are the keys of the first row, and a nested value is
  written as JSON text.

## Missing values

A field that a row lacks is `nil`, and so is an empty CSV field. In hawk, indexing
`nil` gives `nil`, and `<`, `<=`, `>` and `>=` with `nil` are false. So
`where "customer.country == 'UK'"` and `where "qty > 1"` skip rows without those
fields. A misspelt name behaves the same way and is not reported. Arithmetic on `nil`
is still an error.

## Building

```sh
cargo build --release      # needs a C compiler, for the bundled Lua
cargo test
nix build                  # result/bin/hawk
nix develop                # a shell with the Rust toolchain
```
