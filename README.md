# hawk

An awk-like tool for processing data with a short Lua program. It reads and
writes text, CSV and JSON; XML is planned.

```sh
ps aux | hawk '{ 1, 2, 11 }'                            # text: fields by position
hawk -F: 'where "r[3] >= 1000" { 1, 6 }' /etc/passwd    # text with a separator
hawk '{ "customer", "qty" }' orders.csv                 # select columns
hawk 'where "qty > 1" { "customer" }' orders.csv        # filter, then select
hawk -H '{ 2 }' data.csv                                # no header row: by position
hawk 'where "customer.country == [[UK]]"' orders.json   # nested JSON
hawk -o csv '{ "id", "customer.name" }' orders.json     # JSON in, CSV out
hawk -f report.lua                                      # a full program
```

## Programs

A program is Lua. `input` is the stream of rows from the files on the command line,
or from standard input. `where`, `select`, `match`, `expect` and `write` act on `input`
when called on their own.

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
- `match` gives each row to the first rule it passes. A rule is a condition, as for
  `where`, followed by a `select` table:

  ```lua
  match "qty > 10" { "id", "qty" }
        "country == 'UK'" { "id", "customer" }
        { "id" }
  ```

  A last table with no condition takes the rows that no rule took; without one they
  are dropped. If the rules select different columns, the output has all of them.
  `match` is also a method, and its result is a stream.

  In place of the table, a rule may have a function, which can do anything with the
  row. It returns a table to pass on as the row, `r` to pass the row on unchanged, or
  nothing to drop it:

  ```lua
  local big = 0
  match "qty > 10" (function(r)
    big = big + 1
    return { id = r.id, total = r.qty * r.price }
  end)
  ```

  A string condition with nothing after it passes the row on unchanged. A function
  after a condition is always its action, so write `match(f)(function(r) return r end)`
  to pass rows on under a function condition.
- `expect { "id", "total" }` states the columns of a stream. A row with a column
  missing, or with one that is not listed, is an error; a null value is fine. The
  columns come out in the order listed. Where the columns are known from the program,
  as for `select` tables and `match` rules, the check is made before any row is read.
  Rows without names, such as those of a CSV file with no header, must have that many
  fields and are given the names.
- `write(path)` writes a stream to a file, and `write()` to standard output. A
  program that is a single expression has its result written to standard output; a
  table result is a `select` on `input`.
- `write(path, { format = "json" })` chooses the format. Without it, the format is
  that of the file's extension, and failing that the format of the stream's source.
- `source(path, { format = "csv", header = false, columns = { "id", "customer" } })`
  opens another file. All options are optional. For text there is also
  `separator = ":"`.

## Formats

The format of a file comes from its extension: `.csv`, or `.json`, `.jsonl` and
`.ndjson`, or `.txt` and `.log`. Anything else is text. Standard input is JSON if it
starts with a JSON object or array, and otherwise text, so CSV on standard input needs
`-i csv`. `-i` sets the input format and `-o` the format of standard output, which is
otherwise the format of the input.

**Text.** Each line is a row, and its fields are divided by runs of spaces and tabs,
as in awk. `-F` or the `separator` option gives a string to divide them by instead,
and then two separators in a row hold an empty field, which reads as `nil`. Fields are
read by position:

```lua
where "r[3] > 1" { 1, 4 }
select { user = 1, line = 0 }
where "r[0]:find('error')"
```

- Position `0` is the whole line. Only a row that is still the line it was read as has
  one, so it is not available after a `select`.
- A row that is not changed is written back as it was read, with its own spacing. Any
  other row is written with one space between fields, and nothing is quoted.
- There is no header row unless `--header` or `header = true` says so. The first line
  then names the columns, as for CSV, and the names are written as the first line of
  the output.
- Numbers are recognised as for CSV.

**CSV.** The first row is a header unless `-H` or `header = false` says otherwise. An
empty field reads as `nil`. Numbers are recognised when a program reads a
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
- Written as CSV, the columns are the keys of the first row, unless `expect` or
  `select` sets them. A later row that lacks one of them has an empty field, and one
  with a key that is not among them is an error. A nested value is written as JSON
  text.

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
