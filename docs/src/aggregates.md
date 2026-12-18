# Aggregates and windows

- Calling a stream with a table is a `select`: `where "qty > 1" { "customer" }`.
- A `select` with an aggregate among its columns gives one row for each group of
  rows, and its other columns are what the rows are grouped by. With no other columns
  it gives one row for the whole input:

  ```lua
  select { "customer", spend = sum("total"), orders = count() }   -- per customer
  select { sum("qty"), count() }                                  -- one row
  select { 1, total = sum |r => r[2] * r[3]| }   -- text, by position
  ```

  The aggregates are `sum`, `count`, `avg`, `min`, `max`, `first` and `last`. Each
  takes a column name, a position, or a function of the row; `count()` with nothing
  counts rows. A null value is skipped. With no values, `sum` and `count` give 0 and
  the others give nothing. `sum` and `avg` fail on a value that is not a number.
  Groups come out in the order they were first seen.
- An aggregate followed by `:where(condition)` takes in only the rows that pass the
  condition, which is written as for `where`. `:filter(condition)` is another name for
  it, as SQL's `FILTER (WHERE ...)`. It works with and without `:window()`:

  ```lua
  select { "customer", orders = count(), large = count():where "amount > 100" }
  ```
- An aggregate followed by `:over(columns...)` gives each row the aggregate of all the
  rows that have the same values in those columns, or of every row if none are given:

  ```lua
  update { total = sum("pay"):over("dept") }:select { "name", share = |pay / total| }
  ```

  A `where` takes a table of such columns after its condition. Only the condition sees
  them, and the rows that pass keep the columns they had:

  ```lua
  where(|pay > mean|, { mean = avg("pay"):over("dept") })     -- above the department's average
  where(|n > 1|, { n = count():over("email") })               -- every row that shares an email
  ```

  The input is held in memory until it ends. The table takes what `update` does, and a
  name in it that the rows already have is an error.
- An aggregate followed by `:window()` is worked out for each row, from the rows
  around it, and the `select` then gives one row for each input row:

  ```lua
  select {
    "id", "customer",
    total  = sum("amount"):window(),                          -- all rows so far
    per    = sum("amount"):window { by = "customer" },        -- so far, per customer
    moving = avg("amount"):window { preceding = 9 },          -- this row and the 9 before
    all    = sum("amount"):window { preceding = unbounded, following = unbounded },
    before = lag("amount"),                                   -- the row before
    place  = rank():window { by = "customer", order = { desc "amount" } },
  }
  ```

  - `preceding` and `following` are how many rows before and after the row an
    aggregate takes in, or `unbounded`. Left out, they are `unbounded` and `0`, which
    is a running value. Near the ends of the input a frame has fewer rows.
  - A pair puts both ends of the frame on one side of the row: `preceding = { 3, 1 }`
    is from 3 rows before the row to 1 row before it, and `following = { 1, unbounded }`
    is every row after it.
  - `unit` says what `preceding` and `following` count. `"rows"` is the default.
    `"groups"` counts groups of rows that are equal in the `order`. `"range"` is a
    distance in the value of the one `order` column, so
    `{ order = "price", unit = "range", preceding = 10 }` takes in the rows priced up to
    10 below the row. With `"groups"` and `"range"` a frame that ends at the row takes in
    the rows equal to it too.
  - `exclude` leaves rows out of the frame: `"current"` the row itself, `"group"` the
    row and those equal to it in the `order`, `"ties"` those equal to it and not the
    row.
  - `by` gives each key its own window. It takes a column or a list of them.
  - `order` orders the rows of a window, as `sort` does, without changing the order
    of the output. Left out, it is the order the rows arrive in.
  - `lag(column, n)` and `lead(column, n)` give the value `n` rows before and after,
    1 if `n` is left out. `row_number()` is the row's place in its window. `rank()`
    and `dense_rank()` need an `order`; rows that are equal in it share a place, and
    `rank()` then skips places where `dense_rank()` does not. `percent_rank()` and
    `cume_dist()` give a row's place as a fraction of its window, and `ntile(4)`
    gives the number of its quarter. `nth_value(column, n)` gives the value of the
    `n`th row of the frame, and `first_value(column)` and `last_value(column)` its
    first and last.
  - `lag` and `lead` take a third argument to give where there is no such row:
    `lag("amount", 1, 0)`. `nth_value(column, -1)` counts from the end of the frame.
  - A `"range"` distance can be a fraction, and the `order` column can be a
    `decimal`, an `int128`, or a date or time with a duration as the distance.
  - The options are a table, so a window held in a variable is shared by columns:
    `w = { by = "customer", order = "ts" }`, then `sum("amount"):window(w)`.
  - `ignore_nulls = true` makes `lag`, `lead`, `first_value`, `last_value` and
    `nth_value` pass over rows where the column is missing. Aggregates always do.
  - Aggregates with and without `:window()` cannot be mixed in one `select`.
  - Rows are written as they arrive when every windowed column is an aggregate, a
    `lag` or a `row_number` with no `order`, `unit` or `exclude`, and no rows
    following. Anything else holds the input in memory until it ends.
