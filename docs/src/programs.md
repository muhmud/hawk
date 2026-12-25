# Programs

A program is Lua. `input` is the stream of rows from the files on the command line,
or from standard input. `where`, `select`, `match`, `match_all`, `expect`, `begin`,
`update`, `drop`, `finish`, `stop`, `distinct`, `sort`, `summarize`, `head`, `reduce` and `write` act on `input` when
called on their own.

```lua
local orders = source("orders.csv")

local big = orders:where |qty * price > 100|

big:write("big.csv")
big:select { "id", who = "customer", total = |qty * price| }:write()
```

What the program returns is written to standard output. A stream is written as its
rows, and a table selects those columns of `input`: `hawk '{ "id" }'`. Aggregates are
selected from `input` together: `hawk 'return sum("qty"), count()'` gives one row, as
`{ sum("qty"), count() }` does. A function, such as a lambda, keeps the rows of `input`
it passes, as `match` does, so `hawk '|qty > 5|'` is `hawk 'match |qty > 5|'`. A program
that starts with a lambda chains as `match` does: `hawk '|qty > 5| { "id" } |qty < 2| { "id" }'`. One that starts with a table is a `select`, so it chains too:
`hawk '{ "customer", total = sum("qty") }:sort { desc "total" }'`. Any other value is printed as `print()` prints it,
several separated by tabs, so `hawk 'return 6 * 7'` prints `42`. For `-e`, a lone
`false` counts as no result.

- `where` takes a function of the row, or a string holding a Lua expression in which
  column names are variables: `where "qty > 1"`. The row is `r`, so a column can also
  be read by position: `where "r[3] > 1"`. `r[-1]` is the last field, `#r` is the
  number of fields, and `r[0]` is the whole row. `filter` is another name for
  `where`.
- `select` takes a table. A string is a column name and a number is a 1-based
  position, where `-1` is the last column and `0` is the whole row. `name = "column"` renames, and `name = function(r) ... end` computes.
  A name that is not a Lua name is quoted, as in `"order date" = "date"`, which
  hawk's Lua takes for `["order date"] = "date"`.
  Columns come out in the order written, listed and named alike:
  `{ "id", total = |qty * 2|, "customer" }` gives `id`, `total`, `customer`.
- `|qty * 2|` is a function of the row, written as one expression between bars. A
  name in it is a column of the row if the row has one that is not nil, and
  otherwise the name as the rest of the program sees it, so it reads local
  variables and calls functions: `local min = 5; where |qty > min|`.
  - `|r => r.qty * 2|` names the row, for reading a field by position or passing
    the row on: `|r => r[3] > 1|`, `|r => #r|`. It is short for
    `function(r) return r.qty * 2 end`, and a name in it is not a column.
  - `|a, b => a + b|` takes several parameters and `|=> 0|` takes none.
  - A call takes one without brackets, as it takes a string or a table:
    `where |qty > 1| { "id" }`, `sum |qty * price|`, `orders:where |qty > 1|`. This
    holds after the name of a function of hawk's or Lua's, after one the program
    defines with `function` or assigns a function to, after a method name, and
    after a call written without brackets. After anything else, such as a function
    held in a table field, `|` is Lua's bitwise or, and the call needs brackets:
    `t.check(|qty > 1|)`.
  - A name stops being read as a function once the program assigns it a number,
    text, a table or the result of an operator: after `max = 5`, `max | 1` is a
    bitwise or.
  - A `|` inside the bars ends the function, so a bitwise or there goes in
    brackets: `|(flags | 4) > 0|`.
  - A misspelt column is nil, which makes a comparison false.
  - A body of assignments changes the row and gives nothing, for `update` and `map`:
    `update(|qty = qty * 2; note = "big"|)`, `update(|spec.replicas = 5|)` or
    `map(|r => r.qty = 0|)`. A name the row lacks becomes a new field. Assignments
    are divided by `;`. Several targets take `r =>`: `|r => r.a, r.b = r.b, r.a|`, as
    `|a, b = …|` reads `a` and `b` as parameters. `where`, a column of a `select` and
    the rest that need a value refuse such a lambda, so `where |qty = 2|` is an error.
- `update { total = |qty * price| }` keeps every column of the row and adds the
  ones in the table, which are written as the named columns of a `select`. A column
  whose name the row already has replaces it in place. An aggregate needs
  `window()`: `update { rank = row_number():window { order = { desc "qty" } } }`.
  `update` with a function is described under state below.
- `insert` adds rows to a stream: `insert { { id = 9 }, ... }` and `insert(other)`
  add rows, or a stream's, after the last row, and `insert(function)` adds what the
  function returns for each row, and the rows it gives to `emit`. It is given the
  row, and does not change it. Where the rows are added is not fixed.
- `a:merge(b, { key = "id" })` is the rows of `a`, each changed by the rows of `b`
  with its key, and then the rows of `b` whose keys `a` lacks. `key` is a column or a
  list of them, and a null key matches nothing.
  - `matched` says what a row of `b` does to the row of `a` with its key. `true`, the
    default, replaces the fields it has and keeps the rest. A function is given the
    old row and the new, and returns the fields to change, or `nil` to change
    nothing: `matched = |old, new => { qty = old.qty + new.qty }|`. `false` changes
    nothing.
  - `unmatched` says what a row of `b` whose key `a` lacks does. `true`, the default,
    adds it. A function is given it and returns the row to add, or `nil`. `false`
    adds nothing.
  - Rows of `b` apply in their order, so of two with one key the first is added and
    the second changes it.
- `stream:each(function)` runs the stream now and calls the function with each row,
  where `write()` runs it once the program ends. Use it to act on rows before then.
- `map(function)` is `update` with a function that may also drop rows and add them,
  as described under state below. It takes a lambda too:
  `map |qty > 0 and { id = id, half = qty / 2 } or false|`.
- `drop { "secret", 3 }` keeps every column but the ones listed, by name or 1-based
  position.
- `matching "^q[0-9]$"` stands for every column whose name matches a regular
  expression, in the order of the input, wherever a `select`, `drop`, `unpivot` or
  `sort` lists columns, and as the column of an aggregate:

  ```lua
  select {}                                                  -- every column, as it is
  select { "id", matching "^q" }                             -- id, q1, q2, ...
  select { "id", matching }                                  -- id first, then the rest
  select { matching:as("old_{}") }                           -- every column, renamed
  drop { matching "^tmp_" }
  select { "region", sum(matching "^q"):as("{}_total") }     -- q1_total, q2_total, ...
  select { matching [[^q(\d)$]]:as("quarter_{1}") }         -- q1 becomes quarter_1
  ```

  - A pattern passes over the columns the table names, and those an earlier pattern
    chose, so `select { matching, "id" }` moves `id` to the end. `matching` alone,
    or `matching()`, chooses every column. A pattern in an
    aggregate passes over the columns that are not aggregated.
  - A pattern that matches nothing gives no columns. It matches anywhere in a name
    unless anchored, and `(?i)` ignores case. A function of the name works too:
    `matching |name => #name > 30|`.
  - `:as(template)` names the columns chosen: `{}` is the name and `{1}` the first
    group of the pattern.
  - In a Lua string `\d` is written `\\d`, so a pattern with backslashes is easier as a
    long string: `matching [[^q\d$]]`.
  - On JSON, a `select`, `drop` or `unpivot` matches the fields of each row, so rows
    may come out with different columns. An aggregate or a `sort` needs columns
    known before the first row, as CSV with a header and Parquet have.
- `orders:format("%-8s bought %3d", "customer", "qty")` turns each row into one value
  of text. The template is one for Lua's `string.format()`, and each argument after
  it is a column name, a position or a function of the row. A missing value is empty
  text. `orders:format()` with no template gives the row as text output writes it:
  its values with a space between them. A stream that ends with `format` is written
  as text unless a format is chosen, so
  `hawk 'select { "contact.email" } :format()' customers.json` prints bare addresses.
  `orders:format("{customer} bought {qty}")` names the columns in the text itself,
  each written as `%s` would write it.
  It is a step of a stream only: `format(value, style)` on its own formats a typed
  value, so a program writes `input:format(...)`.
