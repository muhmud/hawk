# Combining and reshaping

- `from { { id = 1, name = "a" }, { id = 2, name = "b" } }` is a stream of the rows of
  a Lua table, each a table of named columns. The columns are in the order they first
  appear, and a row without one of them has a null there. Nested tables are arrays and
  objects, as in `update`. Its output is JSON unless a format is chosen. It reads no
  input, so it serves for a small lookup table: `input:join(from { ... }, "code")`.
  A single table of named columns, as `from { id = 1, name = "a" }`, is one row.
- `a:join(b, "customer")` pairs the rows of two streams whose keys are equal:

  ```lua
  orders, people = source("orders.csv"), source("people.csv")
  orders:join(people, "customer"):write()
  orders:left_join(people, { on = { customer_id = "id" } }):write()
  orders:join(people, { on = { "region", customer_id = "id" } }):write()
  ```

  - `on` is a key column that both streams have, or a table of keys. A listed entry is
    a column that both have, which is written once, and `name = column` pairs a column
    of `a` with one of `b`, as `customer_id = "id"`. A name that is not a Lua name is
    quoted, as `"customer id" = "id"`. The keys may also be listed without `on`, as in
    `{ "customer", suffix = "_p" }`. A key is a name, a position or a function of the
    row. A missing key matches nothing.
  - `join` gives only the rows with a pair. `left_join`, `right_join` and `full_join`
    also keep the rows without one, of `a`, of `b` or of both, with nulls for the other
    side. `semi_join` and `anti_join` give the rows of `a` that have a pair or have
    none, as they are. `cross_join(b)` gives every row with every row, and takes no
    keys.
  - A column of `b` with the name of one in `a` has `suffix` added, `_right` unless
    given. Streams without column names give the values of the left row and then the
    right.
  - Rows come in the order of `a`, each with its pairs in the order of `b`, and rows of
    `b` without a pair last.
- `a:concat(b)` is the rows of `a` and then of `b`. `a:union(b)` is the rows of either,
  once each, `a:intersect(b)` the rows both have, and `a:except(b)` the rows of `a` that
  `b` does not have. Rows are equal when all their values are, and rows with column
  names when they have the same names with the same values, in any order.
- A join and the set steps hold both streams in memory until they end.
- `summarize()` gives a row for each column of a stream, holding statistics of its
  values, and `summarize { "type", "nulls", "median" }` only the ones named. The
  columns are those of the input in order, or for JSON every key seen in the order
  first seen. The statistics come out in this order:

  | Statistic | Gives |
  | --- | --- |
  | `type` | the kinds of the values, as first seen, e.g. `integer, text`; a decimal gives its most places, `decimal(2)` |
  | `count`, `nulls` | the values that are not null, and the rows where the column is null or missing |
  | `distinct` | how many different values there are; `7` and `7.0` are one |
  | `min`, `max` | the least and greatest; numbers come before text |
  | `mean`, `stddev` | for a column of numbers, the mean, exact for decimals, and the sample standard deviation |
  | `p25`, `median`, `p75` | the quartiles, between two numbers as `percentile` gives them; for other values, the lower |
  | `mode` | the most common value, or the first seen of those as common |
  | `minlen`, `maxlen` | the fewest and most characters a value is written in |

  A statistic that does not apply to a column, such as the mean of text, is empty.
  `select { matching "^q" }:summarize()` summarizes some columns. `distinct`, `min`,
  `max`, the quartiles and `mode` hold every value in memory until the input ends.
- More aggregates: `count_distinct`, `median`, `percentile(column, 0.95)`, `stddev` and
  `variance` (of a sample), `collect`, which gives an array, `string_agg(column, ", ")`,
  and `all` and `any`, which say whether every value or any value is true. A value is
  true unless it is false, or the text `false` in a CSV or text field.
- `:rollup()`, `:cube()` and `:grouping_sets { ... }` after a `select` with aggregates
  add subtotals. The key columns a subtotal leaves out are empty in its rows:

  ```lua
  select { "region", "city", total = sum("amount") }:rollup()   -- each city, each region, everything
  select { "region", "city", total = sum("amount") }:grouping_sets { "region", "city", {} }
  ```
- `pivot` turns the values of one column into columns, and `unpivot` turns columns
  back into rows:

  ```lua
  pivot { "region", on = "quarter", value = sum("amount") }     -- region, q1, q2, ...
  unpivot { "q1", "q2", name = "quarter", value = "amount" }    -- region, quarter, amount
  ```

  The positional entries of `pivot` are the columns that stay. The new columns are
  the values of `on` in the order first seen, or the ones `columns = { "q1", "q2" }`
  lists. A cell with no rows is empty, or 0 for a count.
- `unnest "tags"` gives a row for each item of an array column. A row whose array is
  empty or missing is dropped, unless `unnest("tags", { keep_empty = true })`. The
  column may be a path of keys into a field: `unnest "order.items"`.
- `skip(n)` drops the first rows and `tail(n)` keeps the last. `sample(100)` keeps that
  many rows chosen at random, and `sample(0.1)` each row with that probability. A
  second argument is a seed, which gives the same rows each run.
- Text is matched with regular expressions: `matches(text, pattern)`,
  `scan(text, pattern)`, which gives every find as an array (of its group, or an
  array of its groups, if the pattern has any),
  `capture(text, pattern)`, which gives the groups of the first find,
  `replace(text, pattern, with)`, where `$1` is the first group, and
  `split(text, pattern)`. `like(text, "a%_")` takes a SQL `LIKE` pattern.
