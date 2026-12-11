# hawk

An awk-like tool for processing data with a short Lua program. It reads CSV today;
JSON and XML are planned.

```sh
hawk '{ "customer", "qty" }' orders.csv                 # select columns
hawk 'where "qty > 1" { "customer" }' orders.csv        # filter, then select
hawk -H '{ 2 }' data.csv                                # no header row: by position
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
- `source(path, { header = false, columns = { "id", "customer" } })` opens another
  file. Both options are optional.

An empty CSV field reads as `nil`. Numbers are recognised when a program reads a
field; a field that is only passed through is written back unchanged.

## Building

```sh
cargo build --release      # needs a C compiler, for the bundled Lua
cargo test
nix build                  # result/bin/hawk
nix develop                # a shell with the Rust toolchain
```
