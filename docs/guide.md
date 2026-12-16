# The hawk guide

An awk-like tool for processing data with a short Lua program. It reads and
writes text, CSV and JSON; XML is planned.

```sh
ps aux | hawk '{ 1, 2, 11 }'                            # text: fields by position
hawk -F: 'where "r[3] >= 1000" { 1, 6 }' /etc/passwd    # text with a separator
hawk '{ "customer", "qty" }' orders.csv                 # select columns
hawk 'where "qty > 1" { "customer" }' orders.csv        # filter, then select
hawk --no-header '{ 2 }' data.csv                       # no header row: by position
ps aux | hawk -H '{ "PID", "COMMAND" }'                 # text with a header row
hawk 'where "customer.country == [[UK]]"' orders.json   # nested JSON
hawk -o csv '{ "id", "customer.name" }' orders.json     # JSON in, CSV out
hawk -f report.lua                                      # a full program
```

## Programs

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
`{ sum("qty"), count() }` does. Any other value is printed as `print()` prints it,
several separated by tabs, so `hawk 'return 6 * 7'` prints `42`. For `-e`, a lone
`false` counts as no result.

- `where` takes a function of the row, or a string holding a Lua expression in which
  column names are variables: `where "qty > 1"`. The row is `r`, so a column can also
  be read by position: `where "r[3] > 1"`. `r[-1]` is the last field, `#r` is the
  number of fields, and `r[0]` is the whole row. `filter` is another name for
  `where`.
- `select` takes a table. A string is a column name and a number is a 1-based
  position, where `-1` is the last column and `0` is the whole row. `name = "column"` renames, and `name = function(r) ... end` computes.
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
- Types that CSV, text and JSON have no way to write down are made by converting.
  Each type is a function of a value, and `cast(column, type)` converts a column
  wherever a column is named:

  ```lua
  select { "customer", id = cast("id", uuid), price = cast("price", money) }
  { "customer", total = sum(cast("net", money, "EUR", 2)) }
  where |ip(addr):within("10.0.0.0/8") and decimal(amount) > 0.5|
  ```

  | Type | Holds | Read from and written as |
  |---|---|---|
  | `int128` | a whole number of up to 128 bits | `18446744073709551614` |
  | `decimal` | an exact number of any size | `12.50` |
  | `money` | a decimal in a currency | `12.50 EUR` |
  | `uuid` | a UUID | `0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b` |
  | `ip` | an IPv4 or IPv6 address, or a network | `10.1.2.3`, `10.0.0.0/8` |
  | `bytes` | bytes | the bytes of the text; written as hex, `6869` |
  | `timestamp` | a moment, the same everywhere | `2024-03-01T12:00:00Z`; a number is seconds since 1970 |
  | `datetime` | a date and time with no zone | `2024-03-01T12:00:00` |
  | `date` | a date | `2024-03-01` |
  | `time` | a time of day | `12:00:00` |
  | `duration` | a length of time | `1h 30m`, `PT90S`; a number is seconds |
  | `enum { ... }` | one of a list of labels | the label |

  - `cast` passes anything after the type on to it, such as the currency above.
  - `+`, `-`, `*` and `/` on an `int128` or a `decimal` are exact, and dividing gives
    a `decimal`. A plain number that meets one is taken as written, so
    `decimal("10") * 1.1` is `11.0`.
  - Money adds to and compares with money of its own currency, and is multiplied and
    divided by numbers. Mixing currencies is an error. `m.amount` and `m.currency`
    give its parts.
  - `money(amount, currency, places)` keeps the money to that many decimal places.
    It is rounded when made and after each sum, half away from zero, so
    `money(10, "EUR", 2) / 3` is `3.33 EUR`. Without `places` nothing is rounded.
    A fourth argument is how to round: `"half_up"` (the default), `"half_even"`,
    which is banker's rounding, `"half_down"`, `"up"`, `"down"`, `"ceiling"` or
    `"floor"`.
  - `format(value, style, places)` gives the text of a value in a chosen form. Either
    of `style` and `places` can be left out. `places` rounds a number or money, and
    money without it keeps the places it has. `style` is a pattern for money, in
    which `%a` is the amount and `%c` the currency; `"hex"`, `"base64"` or `"text"`
    for bytes; `"plain"` or `"upper"` for a uuid; and a `strftime` pattern for a date
    or time. `format(m, "%c %a", 2)` is `EUR 1234.50`.
  - Dates and times are read as ISO 8601. Any other form needs its `strptime`
    format: `timestamp(r.at, "%d/%b/%Y:%H:%M:%S %z")`, or
    `cast("at", timestamp, "%d/%b/%Y:%H:%M:%S %z")`. A timestamp read without an
    offset is in UTC, and a timestamp gives its date, time and parts in UTC.
  - A time zone is named after the value, or after its format, e.g.
    `"Europe/London"`. For a `timestamp` it says where a date and time without an
    offset is: `timestamp("2024-07-01 13:00", "Europe/London")`. For the other three
    it says where to read the clock at a timestamp:
    `datetime(ts, "America/New_York")`, `date(ts, "Europe/London")`.
    `format(ts, "%H:%M %Z", "Asia/Tokyo")` writes a timestamp as the clock there
    reads. To group by local days, bucket the local datetime:
    `bucket(datetime(ts, "Europe/London"), days(1))`.
  - Two dates or times of one type subtract to a `duration`, and take `+` and `-`
    with one. `seconds(n)`, `minutes(n)`, `hours(n)` and `days(n)` make durations,
    where a day is 24 hours. `t.year`, `t.month`, `t.day`, `t.weekday` (1 is Monday),
    `t.hour`, `t.minute` and `t.second` give the parts, `t.unix` a timestamp's
    seconds since 1970, and `d.seconds` the length of a duration.
  - `bucket(column, size)` gives the start of the span of time a row falls in, which
    groups rows by time. Text in the column is read as a timestamp:

    ```lua
    select { minute = bucket("ts", minutes(1)), requests = count(), slow = max("ms") }
    ```
  - A window can reach back by time, with a `range` frame ordered by a date or time:

    ```lua
    select { "ts", recent = sum("ms"):window { order = cast("ts", timestamp), unit = "range", preceding = minutes(5) } }
    ```
  - An enum is a type a program makes from a list. Its values order by their place in
    the list, against each other and against a label, and a value outside the list is
    an error:

    ```lua
    level = enum { "low", "medium", "high" }
    return select { "ts", level = cast("level", level) }:where 'level >= "medium"'
    ```
- `from { { id = 1, name = "a" }, { id = 2, name = "b" } }` is a stream of the rows of
  a Lua table, each a table of named columns. The columns are in the order they first
  appear, and a row without one of them has a null there. Nested tables are arrays and
  objects, as in `update`. Its output is JSON unless a format is chosen. It reads no
  input, so it serves for a small lookup table: `input:join(from { ... }, "code")`.
  A single table of named columns, as `from { id = 1, name = "a" }`, is one row.
- `a:join(b, "customer")` pairs the rows of two streams that are equal in a column,
  or in a list of them:

  ```lua
  orders, people = source("orders.csv"), source("people.csv")
  orders:join(people, "customer"):write()
  orders:join(people, { left = "customer_id", right = "id", kind = "left" }):write()
  orders:join(people, { "customer", kind = "left" }):write()
  ```

  - `on` names key columns that both streams have, and each is written once. They may
    also be listed before the options, as in `{ "customer", kind = "left" }`. `left`
    and `right` name them when they differ. A key is a name, a position or a function
    of the row. A missing key matches nothing.
  - `kind` is `"inner"` (the default), `"left"`, `"right"` or `"full"`, which keep
    the rows without a pair of one side or both; `"semi"` and `"anti"`, which give the
    left rows that have a pair or have none; or `"cross"`, every row with every row,
    which takes no keys.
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
- A SQLite database is a source. Files ending `.db`, `.sqlite` or `.sqlite3` are read
  as one, or any file with `-i sqlite`:

  ```sh
  hawk --table orders 'where "total > 10" { "id", "total" }' shop.db
  hawk --query 'select * from orders where paid' '{ "customer", spent = sum("total") }' shop.db
  ```

  ```lua
  orders = source("shop.db", { table = "orders" })
  people = source("shop.db", { query = "select name as customer, city from people" })
  orders:join(people, "customer"):write()
  ```

  - A database with one table needs neither `table` nor `query`.
  - Columns keep their types. Text in a column declared `DECIMAL` or `NUMERIC` is a
    `decimal`, `DATE` a `date`, `TIME` a `time`, `UUID` a `uuid`, and `JSON` an array or
    object. `DATETIME` and `TIMESTAMP` give a `timestamp` if the text has an offset
    and a `datetime` if not. `BOOLEAN` gives true and false, and a blob gives `bytes`.
    Text that does not fit its declared type stays text. SQLite itself keeps a
    number in a `DECIMAL` column as a float, so `12.50` is read as the decimal `12.5`.
  - The database is opened read-only. Output is CSV unless another format is given.
- An input named `tcp://host:port` or `unix://path` listens on a socket and reads the
  rows that connections send to it, which is a way to feed hawk from another system:

  ```sh
  hawk 'where "level == \"error\"" { "at", "message" }' tcp://:9000
  kafka-console-consumer --topic logs ... | nc localhost 9000
  ```

  ```lua
  source("unix:///run/hawk.sock", { format = "csv", connections = 1 })
  ```

  - `tcp://:9000` listens on every interface, and `tcp://127.0.0.1:9000` on one.
  - The rows are JSON, one to a line, unless a format is given. Any number of
    connections may send at once, and their lines are merged as they arrive. With CSV,
    each connection starts with the header row.
  - Rows are written as they arrive. The input ends at Ctrl-C, or once
    `--connections N` (`connections = N`) connections have closed. Steps that need
    every row, such as `sort` and aggregates, give their result then.
- `-u` writes what the program gives back into the file it read, as `sed -i` does:
  `hawk -u 'where |qty > 0|' orders.csv`.
  - Each file is run on alone, so `hawk -u 'where |qty > 0|' a.csv b.csv` rewrites
    each with its own rows. An aggregate gives each file its own totals.
  - A file is written back in its own format, so `-o` cannot name another. A YAML or
    TOML file is edited in place and keeps its comments.
  - A file is replaced only when its run succeeds. The first file that fails stops the
    run and is left as it was. Files before it stay rewritten.
  - A stream the program sends elsewhere with `write("other.csv")` still goes there.
    A program that gives no stream leaves the file empty, as `sed -i -n` does.
    `print()` still writes to the terminal.
  - Standard input, a socket, and SQLite and spreadsheet files cannot be rewritten.
- `-o table` draws the result as a table to read. It is also a format for `write()`.
  `--table-style` chooses how it is drawn: `box`, which is the default, `ascii` or
  `markdown`. `write { format = "table", style = "ascii" }` does so for one output.

  ```
  ╭────┬──────────┬────────╮    +----+----------+--------+    | id | customer | amount |
  │ id │ customer │ amount │    | id | customer | amount |    |---:|----------|-------:|
  ┝━━━━┿━━━━━━━━━━┿━━━━━━━━┥    +----+----------+--------+    |  1 | ann      |   12.5 |
  │  1 │ ann      │   12.5 │    |  1 | ann      |   12.5 |    |  2 | bob      |        |
  │  2 │ bob      │        │    |  2 | bob      |        |
  ╰────┴──────────┴────────╯    +----+----------+--------+
  ```

  - When standard output is a terminal and nothing chooses a format, the result is
    drawn as a table. A result of one row with one value is then written as that
    value alone, so `hawk '{ n = count() }' orders.csv` prints `10`. Piped or
    redirected output keeps the format of the input.
  - On a terminal, a table taller or wider than the screen is shown whole in hawk's
    pager, the one Ctrl-X opens in the REPL: the header stays put, the arrow keys
    scroll by rows and columns, `/` searches, `y` and `Y` copy, and `q` leaves. A `…`
    column stands for the columns to the right, and the top border counts the columns
    hidden on each side, e.g. `← 3` and `+10 →`. Keys
    come from the terminal, so it works when the input is piped in too.
    `$HAWK_PAGER` names a program to use in its place, such as `less`, which then
    has `LESS` set to `SFRX` unless it is already set. `--no-pager`, or an empty
    `$HAWK_PAGER`, turns paging off.
  - A column of numbers is set to the right. A missing value is an empty cell.
  - Widths count what the terminal shows, so `日本語` takes six columns.
  - A cell is one line. A line break, a tab or any other control character in a value
    is written as an escape such as `\n`, so a value cannot break the table or send
    codes to the terminal.
  - Without a pager, a table too wide for the terminal has its widest columns cut
    short with `…` (`...` in the other styles), to no less than ten characters, and then columns dropped from the right,
    with a `…` column in their place and their count in the top border, e.g.
    `+13 →`. A table written to a file or a pipe is never cut.
  - JSON rows with different keys give a column for every key seen.
  - Every row is held until the input ends, as the widths depend on all of them. With
    an input that listens, a table is drawn for each second's rows, or each thousand.
- `hawk --repl [files]` is an interactive mode. Each entry is Lua, as in a program, and
  an entry that gives a stream shows its rows as a table:

  ```
  $ hawk --repl orders.csv
  hawk> big = where "total > 100"
  hawk> big { "customer", n = count() }
  +----------+---+
  | customer | n |
  +----------+---+
  | ann      | 2 |
  +----------+---+
  (1 row)
  hawk> people = source("people.csv")
  hawk> big:join(people, "customer"):head(5)
  ```

  - The files are the stream that `where`, `select` and the rest read, as in a
    program. With no files, open one with `source()`.
  - A name set in one entry is there in the next, and so is a `local` declared at the
    top level of an entry. A `local` inside a function or a block stays in it.
  - On a terminal the REPL takes the whole screen: what entries gave above, the entry
    being typed below, and a status line. Enter runs an entry once it is whole Lua,
    and otherwise starts a new line, as an open `{` does. Alt-Enter (or Shift-Enter,
    or Ctrl-J) always starts one.
  - Keys:

    | Key | Does |
    | --- | --- |
    | Tab | complete a name, a method after `:`, a column inside a string, a path inside `source('…'`, or a command; Tab again goes through the choices |
    | `.mouse` | the mouse wheel scrolls, on or off. It is off at first, so the terminal selects text with the mouse; when on, hold Shift to select |
    | `.vi` | vi keys on or off: Esc for normal mode, the mode in the status line; `set editing-mode vi` in `~/.inputrc` starts with them on; in normal mode `l`, Right or `$` on the last character takes the ghost text; `y`, `d` and `c` copy to the system clipboard and `p` and `P` paste from it, as Vim's `clipboard=unnamedplus` does |
    | `.log` | the last lines the servers logged; see [Serving](#serving) |
    | Up, Down | move between lines, then through earlier entries that start with what was typed |
    | Right, End | at the end, take the dimmed rest of an earlier entry; Alt-Right takes one word |
    | Ctrl-R | search earlier entries for words |
    | Ctrl-E | edit the entry in `$VISUAL` or `$EDITOR` |
    | Ctrl-X | show the last table on the whole screen: arrows, PageUp, PageDown, Home, End; `/` searches it and `n`, `N` go to the next and previous find; `y` copies the rows shown and `Y` the whole table, as tab-separated text, through the terminal (OSC 52); `[` and `]` go to the tables before and after; `q` returns |
    | PageUp, PageDown | scroll what entries gave |
    | Ctrl-C | stop the entry running, or clear the one being typed |
    | Ctrl-L | clear the screen |
    | Ctrl-D | leave, when nothing is typed |

    A table shows its first 15 rows and the columns that fit, and Ctrl-X shows the
    rest. The line under it gives the rows and, when some are hidden, the columns,
    e.g. `(50,000 rows · 7 of 20 columns)`.
  - When entries are piped in, as in `hawk --repl < entries.lua`, each line is read
    as typed, and an entry that is not whole Lua carries on to the next line.
  - Every entry reads its files again, so it sees a file as it is then.
    `:snapshot()` reads a stream once, at the first entry that shows it, and holds
    its rows in memory for the entries after:

    ```
    hawk> orders = source("big.csv"):snapshot()
    hawk> errors = source("tcp://:9000", { connections = 1 }):where "level == 'error'":snapshot()
    ```

    A later change to the file is not seen. `at` does not give row numbers for the
    held rows.

    The rows are held by column, so an aggregate over a snapshot takes about what it
    takes over Parquet. Snapshots together hold at most `--memory` (`512M`, `4G`;
    half the machine's memory by default). Past it, the columns used least recently
    go to files in `--temp-dir` (`$TMPDIR` by default), and come back into memory
    when an entry uses them. The files are removed when hawk ends.
  - `.format csv` (or `json`, `yaml`, `text`, `table`) changes how results are shown,
    as does `-o`. `.help` lists the commands, and `.quit` or Ctrl-D leaves.
  - `-f file.lua` runs a file first, to set up names.
  - Entries are remembered in `~/.hawk_history.jsonl`, an entry of several lines as
    one. Piped-in entries are remembered in `~/.hawk_history`.
- YAML is read and written. Files ending `.yaml` or `.yml` are read as YAML, as is any
  input with `-i yaml`, and `-o yaml` writes it:

  ```sh
  hawk -o csv '{ "kind", name = |metadata.name| }' manifests.yaml
  hawk -i csv -o yaml 'where "total > 100"' orders.csv
  ```

  - A document that is a sequence gives a row for each item, and a document that is a
    mapping is one row. A file may hold several documents divided by `---`.
  - `source("values.yaml", { rows = "spec.containers" })` takes its rows from a value
    inside each document, as for JSON.
  - Anchors, aliases and merge keys (`<<`) are resolved.
  - Types follow YAML 1.2: only `true` and `false` are booleans, so `yes` and `on`
    are strings. A date such as `2024-03-01` is a string until `cast` or `date()`
    makes it a date.
  - Output is one sequence with an item for each row, which reads back as the same
    rows. A stream with no rows is written as `[]`. Rows read from a file whose
    documents are all mappings are written as documents, with `---` between them, so
    `hawk . config.yaml` gives a mapping back and not a sequence of one item.
  - A YAML file written back to itself is edited in place: only the lines that hold a
    change are touched, and comments, blank lines, quoting, anchors and the digits of
    numbers stay as they were written.

    ```sh
    hawk 'update(function(r) r.spec.replicas = 5 end):write("deploy.yaml")' deploy.yaml
    hawk 'where(|kind ~= "Secret"|):write("all.yaml")' all.yaml
    ```

    - A change to a value that has an anchor shows through each alias of it. A key
      that a merge brings in is set beside the merge when it is changed.
    - A part that cannot be edited is written again, without the comments inside it:
      a list put in another order, keys put in another order, a mapping that becomes
      a list. The rest of the file is kept.
    - The whole file is written again, with a warning if it had comments, when its
      rows are sorted, when documents are added to it, and when it is over 16 MB. An
      edit takes about 60 times the size of the file in memory.
    - A file read with a `rows` path is not edited. Written back, it holds only the
      rows.
- XML is read and written. Files ending `.xml` are read as XML, as is any input with
  `-i xml`, and `-o xml` writes it:

  ```sh
  hawk -o csv 'source("orders.xml", { rows = "orders.order" }):select({ id = "@id", "customer" })'
  hawk -i csv -o xml . orders.csv
  ```

  - An element that holds only text is that text, and an empty one is null. An
    element with attributes or elements inside is an object: an attribute `id` is
    the key `@id`, and text beside them is the key `#text`.
  - Elements of one name inside the same parent are a list. An element that may
    repeat is a list only when it does, so one `<item>` is an object and two are a
    list. A `rows` path gives a row for each either way.
  - A document is one row, with the root element as its only key. `rows` takes the
    rows from inside it, as for JSON.
  - Text is a number where it looks like one, as for CSV, and the space around it is
    dropped. Comments, processing instructions and the `<?xml ?>` line are not kept,
    so a file written back to itself loses them.
  - Written, one row with one key is that element, which is how a document is read.
    Anything else is a `<rows>` element with a `<row>` for each row.
- Parquet is read and written. Files ending `.parquet` or `.pq` are read as Parquet,
  and `-o parquet` or `write("out.parquet")` writes it:

  ```sh
  hawk '{ "customer", total = sum(|price * qty|) }' orders.parquet
  hawk 'write("orders.parquet")' orders.csv
  ```

  - A column is read with its type: a decimal is a decimal, a date a date, a timestamp
    a timestamp. A struct is an object, and a list or a map is a list or an object.
    A timestamp is taken to be in UTC.
  - Written, a file reads back as the rows were, and each column has the type that
    fits all its values. Files are compressed with zstd.
    - A typed column is whole numbers, floats, decimals, booleans, dates,
      timestamps or text. Decimals take the largest number of digits after the
      point that any has, so `1.5` beside `2.25` reads back as `1.50`.
    - Untyped text, such as a CSV field, is whole numbers or decimals when each
      value prints back as it was, e.g. `7` and `-1.50`. Anything else, such as
      `007`, `1e3` or `-0.00`, is kept as text, and reads back untyped.
    - A column of values of more than one kind, such as `1` and `"two"`, or of a
      kind Parquet has no type for here, such as a list, an object or a duration,
      is written in hawk's own encoding, which other tools see as bytes.
    - The file's `hawk` metadata names the untyped and encoded columns, e.g.
      `{"version":1,"untyped":["code"],"encoded":["tags"],"labels":[]}`.
    - The rows are held until the last has come, as a column's type comes from all
      of them. Past `--memory`, they go to files as a snapshot's do.
  - Only the columns a program uses are read from the file, so a query over two
    columns of a wide file costs two columns.
  - A decimal column is summed, counted and searched for its least and greatest as
    whole numbers.
  - A `where` and a select of aggregates are worked out from the columns, without
    rows being built or Lua being called, when what they read is simple enough:

    ```lua
    where(|qty > 5 and price * qty < 100.5|)
      :select { "customer", n = count(), total = sum(|price * qty|), last = max("day") }
    ```

    That is a test or an aggregate of columns, numbers, text, `true`, `false` and
    `nil` joined by `+`, `-`, `*`, `/`, `//`, `%`, `^`, `..`, the comparisons, `and`,
    `or`, `not`, `#` and brackets, written as a lambda or as text, and key columns
    given by name. So is a call of `math.abs`, `math.floor`, `math.ceil`,
    `math.sqrt`, `math.max`, `math.min`, `string.lower`, `string.upper`,
    `string.len` or `string.sub`, as in `name:lower()`, unless the program has
    replaced the function or a column is called `math` or `string`. Anything else,
    such as a call of another function or a local of the program, is worked out row
    by row as for any other format. A row with a null in a column that is read, or a
    decimal too long for a number, is left to Lua on its own, as is a decimal that
    meets `//`, `%`, `^`, `..` or one of those functions. The results are the same
    either way. `--explain` names on standard error each lambda that Lua runs, and
    why, e.g. ``|a > lim| runs in Lua, as it reads `lim`, a local of the program``.
  - For a format read a row at a time, such as CSV, such an expression is worked
    out for each row without calling Lua, which Lua does instead for a row it
    cannot be sure of, such as one with a null.
  - A `where` whose test is worked out from the columns passes over a row group
    whose statistics show that no row of it can pass, e.g. `where(|id > 990000|)`
    on a file sorted by `id`. A row group with a null in a column the test reads
    is always read.
  - The row groups of a Parquet file after the first are decoded on other threads,
    one for each core unless `-j`/`--threads` says otherwise, or `threads(n)`
    for one stream:

    ```lua
    threads(2):select { "customer", total = sum(|price * qty|) }
    ```

    Where a select of counts, sums, mins and maxes, after any number of `where`s,
    can be worked out without Lua, those threads also work it out for their row
    groups, and the results are merged in the order of the file. Anything else
    runs on one thread, and the rows keep their order.
  - CSV and TSV larger than a few MB are read the same way: the file is cut into
    chunks where rows end, threads parse them, work out such a select or the `where`s
    a stream starts with, and the rows reach the program in the order of the file.
    A `sort` whose keys are columns or expressions that need no Lua, written out
    with at most `where`s, a `select` after it, `head` and `skip`, is worked out on
    those threads too: each works out the keys of its rows and writes them, and the
    rows are ordered by their keys alone. The same holds for Parquet and NDJSON.
    A quote inside a field that does not start with one, as in `ab"c`, may mean a
    chunk was cut inside a row, so from there the file is read on one thread.
  - A file is read from a path, not from standard input. With no `-o`, the result
    of a program that reads Parquet is written as CSV when it is not shown as a table.
- Spreadsheets are read: Excel (`.xlsx`, `.xlsm`, `.xlsb`, `.xls`) and OpenDocument
  (`.ods`). They are not written.

  ```sh
  hawk '{ "customer", total = sum(|price * qty|) }' orders.xlsx
  hawk --table People -o csv . book.xlsx
  ```

  - The rows are those of the first sheet, or of the one named with `--table` or
    `source("book.xlsx", { table = "People" })`. The first row names the columns, unless
    `--no-header` is given. Empty rows are skipped.
  - A number is an integer if it is whole and otherwise a decimal. A date cell is a
    date, or a datetime if it has a time of day.
  - A formula gives the value saved in the file for it. hawk calculates nothing, so
    a file written by a program that saved no values gives null there.
- logfmt is read and written (`-i logfmt`, `-o logfmt`, files ending `.logfmt`). A
  line is a row: `level=info msg="it works" took=3`. A key with no `=` is `true`, a key
  with nothing after its `=` is null, and a value is a number where it looks like
  one unless it is quoted.

  ```sh
  hawk -i logfmt '{ "level", total = sum("took") }' app.log
  ```
- `.env` files and Java properties files are read and written (`-i env`,
  `-i properties`; files named `.env` or `.env.*`, or ending `.env` or
  `.properties`). A file is one row.

  ```sh
  hawk -o json . .env
  hawk 'update(function(r) r.db.port = 6543 end):write("app.properties")' app.properties
  ```

  - env: `export` before a name, single and double quotes, a quoted value over
    several lines, and a comment after an unquoted value are read.
  - properties: a key with dots is a path, so `db.port=5432` is read as
    `{ db = { port = 5432 } }`, and written back as `db.port`. An item of a list is
    written under its position from 0, `hosts.0=a`.
  - Written back to itself, a file is edited: comments, empty lines and the lines of
    unchanged keys stay as written, a changed value has its line written again, and
    a new key goes at the end.
- TOML is read and written. Files ending `.toml` are read as TOML, as is any input with
  `-i toml`, and `-o toml` writes it:

  ```sh
  hawk '{ name = |package.name|, version = |package.version| }' Cargo.toml
  hawk -o csv 'source("Cargo.toml", { rows = "bin" })'
  hawk 'update(function(r) r.package.version = "0.2.0" end):write("Cargo.toml")' Cargo.toml
  ```

  - A file is one table, and so one row. `rows` takes the rows from a value inside
    it, as for JSON.
  - A date or time is a string until `cast` or `date()` makes it a date.
  - Output is one document, so a stream of more than one row is an error. A table
    is written under a `[header]`, and a list of tables under `[[header]]`s. TOML has
    no null, so a field that is null is left out.
  - A TOML file written back to itself is edited in place, as YAML is: comments,
    spacing and the order of keys stay as written. A change of key order alone is
    not written, as the order carries no meaning in TOML.
  - An input is read whole before its first row is used.
- `sort { "customer", desc "total" }` orders rows by the listed columns, where `desc`
  means from high to low. A column may also be a position or a function of the row.
  Numbers are ordered by value, text by its bytes and false before true, a missing
  value comes last in
  either direction unless the column is given as `nulls_first "total"`, and in a column that holds both numbers and text, the numbers come first: `007, 10, 9` sorts as `9, 10, 007`.
- `reduce(0, |total, r => total + r[2]|)` works out one value from
  all the rows. The function is given the value so far and a row, and returns the new
  value, starting from the first argument. The stream is one row holding the last
  value, or the value itself as the row if it is a table.
- The program `.` writes the input as it is, and is short for `input`:
  `hawk . orders.json`. With no program and no files, hawk does the same to standard
  input: `cat orders.json | hawk`. The output has the format of the input, on a
  terminal too, where any other program draws a table: `hawk . orders.csv` prints
  CSV, and `hawk -o table . orders.csv` draws it.
- `head(5)` passes on the first 5 rows. Once every output of a program has the rows
  it can use, the input is read no further, so `head(1)` on a large file is
  immediate, after `begin` and `match` too. A program that also aggregates the same
  input, or runs a `match` action or an `update` function, still reads all of it. `sort { ... } :head(5)` holds only the rows it will
  pass on, whatever the size of the input.
- `distinct()` drops a row that repeats an earlier one. `distinct { "customer" }`
  passes on the first row for each customer.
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
  after a condition is always its action, so write `match(f) |r => r|`
  to pass rows on under a function condition.
- `match_all` is `match`, except that a row goes to every rule it passes, so it may be
  written more than once. Its last table still takes only the rows no rule took.
- `between(|status == "open"|, |status == "closed"|)` passes the rows from one that
  meets the first condition to the next that meets the second, both included, and
  does so again from each later row that meets the first. A row that meets both is
  passed alone. It is awk's `/start/,/stop/`.
- `stop "id == 'END'"` drops the rest of an input from the first row that passes the
  condition, including that row. Rows are passed on again from the next input. Other
  streams on the same source are not affected.
- `begin`, `update`, `map` and `finish` hold a stream's own state:

  ```lua
  orders
    :begin |columns => { spend = {} }|
    :map(function(r, s)
      s.spend[r.customer] = (s.spend[r.customer] or 0) + r.qty * r.price
      return false
    end)
    :finish(function(s, emit)
      for customer, total in pairs(s.spend) do emit { customer = customer, spend = total } end
    end)
  ```

  - `begin` runs before the first row and is given the column names, if they are
    known. What it returns is the state. Every function of a later step of that
    stream is passed it after the row.
  - `update` is given a table that is a copy of the row, and changes it. The table is
    then passed on as the row. Returning another table passes that on instead.
    Columns keep their order, and new ones follow.
    A column that is missing in the row is `nil` in the table, and is still passed on.
    `null` writes a missing value where `nil` cannot, such as into a new table:
    `return { id = r.id, note = null }`.
  - `finish` runs after the last row. The stream is the rows that reached it, then
    the rows it gives to `emit`.
  - `map` is given the row as `update` is, and may also return `false` to drop it.
    It and `match` actions are passed `emit` after the state, to add rows before
    the row itself: `function(r, s, emit)`.
- `at` describes the row being processed: `at.row` is its number in its source,
  `at.input_row` its number in its input, and `at.input` the name of the input, which
  is the path of a file or `-` for standard input. In `finish`, `at.row` is the number
  of rows read. In a string condition `at` and `r` are never columns; a column with
  one of those names is `r.at` or `r.r`.
- `expect { "id", "total" }` states the columns of a stream. A row with a column
  missing, or with one that is not listed, is an error; a null value is fine. The
  columns come out in the order listed. Where the columns are known from the program,
  as for `select` tables and `match` rules, the check is made before any row is read.
  Rows without names, such as those of a CSV file with no header, must have that many
  fields and are given the names.
- `-v name=value` on the command line gives the program a name to read, and may be
  repeated: `hawk -v min=5 'where |qty > min|' orders.csv`. The value is read as a
  field of text is, so `5` is a number and `007` is text.
- `env.HOME` reads an environment variable, in the same way. One that is not set is
  nil.
- `write(path)` writes a stream to a file, and `write()` to standard output. A
  program that is a single expression has its result written to standard output; a
  table result is a `select` on `input`.
- `write "out/{customer}.csv"` sends each row to the file it names: a column name
  in braces stands for the row's value, and a number is a position, as in `"{1}.txt"`. `write |"out/" .. customer:lower() .. ".csv"|`
  works the name out with a function of the row. The columns used stay in the
  output. Each file has the format of its extension and its own header row, and is
  emptied the first time a run writes to it. Up to 256 files are held open, and the
  one used longest ago is closed for another and added to later. A TOML, XML or
  Parquet file is written whole, so it is held open to the end.
- `write` takes more options with or without a path: `style` for a table,
  `separator = "\t"` for what goes between the fields of text, CSV and TSV,
  `header = false` to leave out their header row, and `pretty = true` for JSON
  indented over several lines.
- `write(path, { format = "json" })` chooses the format, and `write { format = "json" }`
  does so for standard output. Without it, the format is that of the file's
  extension, and failing that the format of the stream's source.
- `source(path, { format = "csv", header = false, columns = { "id", "customer" } })`
  opens another file. All options are optional. For CSV and text there are also
  `separator = ":"` and `comment = "#"`, and for CSV `ragged = "error"`.

## Serving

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

- `serve "http://:8080"` listens on every interface, `http://127.0.0.1:8080` on
  one, and port 0 on any free port. hawk prints where it serves on standard error.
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
  `source()`, and `schema`; see [Schemas](#schemas). Params and query values are read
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
  [Stores](#stores).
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
  slow one holds up the rest.
- Each request is logged on standard error with its query string, e.g.
  `2026-12-15T14:02:11Z GET /data/orders?limit=10 200 12ms 3.4KB`.
- The first Ctrl-C or SIGTERM stops taking requests, which then get 503, lets those
  in flight finish, and exits. A second exits at once.
- The full-screen REPL serves between entries, so a route can be tried with curl,
  changed at the prompt, and tried again. A request that comes while an entry runs
  waits for it. The footer counts the requests answered and failed, and `.log`
  shows the last 1,000 lines logged. The REPL that reads lines does not serve.

## Schemas

A schema names the fields a row has and the type of each. It converts rows to those
types, and fails on rows that do not fit:

```lua
local order = schema {
  id       = types.integer,
  customer = types.text { max = 80 },
  qty      = types.integer { min = 1 },
  price    = types.money,
  placed   = types.date,
  status   = types.enum { "new", "paid", "shipped" },
  note     = types.optional(types.text),
  lines    = types.list(schema { sku = types.text, n = types.integer }) { min = 1 },
}
return input:schema(order)
```

- `types` holds `integer`, `number`, `text`, `boolean`, `any`, and hawk's kinds:
  `decimal`, `money`, `date`, `time`, `datetime`, `timestamp`, `duration`, `uuid`,
  `ip`, `int128` and `bytes`. A name it lacks is an error where it is written, so
  `types.intger` fails at once. `local t = types` shortens it.
- Calling a type with options narrows it: `min` and `max` bound a number, or the length
  of text or a list, and `matches` is a regular expression that text must match.
- More options work on any type:
  - `default` fills in a missing field: a value, or a function called with nothing,
    e.g. `types.text { default = "new" }`. A field the row lacks, or empty CSV text,
    is missing. An explicit `null` is not, as in SQL. `types.integer { serial = true }`
    takes the next number of a sequence that starts at 1, also on rows that then fail.
  - `check` is a function that gives false for a value that does not fit:
    `types.integer { check = |v => v % 2 == 0| }`. It is passed the value and the
    row, so `|v, row => v >= row.starts|` compares fields, and a lambda without
    parameters sees the row's fields by name: `|qty % 2 == 0|`. A table names them,
    e.g. `check = { even = |v => v % 2 == 0| }`, so that a problem says
    `fails check even`. A null value passes, as in SQL.
  - `generated` computes a field from the row, e.g.
    `total = types.decimal { generated = |qty * price| }`. A row cannot give it.
  - `description` describes the field.

  `types.decimal { places = 2 }` rounds to two places, half away from zero.
- The second argument of `schema()` takes `strict`, `check` for checks of the whole
  row, e.g. `{ check = { dated = |ends >= starts| } }`, `key`, the field or list of
  fields that names a row, and `description`.
- Each row is filled in, converted and bounded, then its generated fields are
  computed, then its fields are checked, and then the row.
- `types.optional(t)` may be missing or null; every other field is required unless it
  has a default.
  `types.enum { ... }` is one of its labels, `types.list(t)` a list of `t`, and a
  schema used as a type is an object.
- A field the schema lacks is a problem, as is a missing required one.
- Values are converted: the text `"5"` is the integer 5, and `"2026-01-02"` a date.
  `schema({ ... }, { strict = true })` takes a typed value, as JSON has, only as its
  own kind, so the JSON string `"5"` is not an integer. Untyped text, as CSV and
  query strings give, is converted either way.
- `stream:schema(order)` passes on rows that fit, with the schema's fields in its
  order. Once a row does not fit, it reads on for up to 100 problems and fails with
  them, e.g. `row 3: qty: is below 1`.
- `order:check(row)` gives the row converted, or `nil` and a list of problems, each
  with `field` and `message`.

## Stores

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
  program: it has no log, and pages that do not fit `--memory` go to a file under
  `--temp-dir`, which is removed at the end.
- `shop:table(name, schema)` declares a table. Its rows fit the schema, which fills
  them in and checks them as [Schemas](#schemas) says. A field added to the schema
  is filled in on the stored rows, by its default. A stored field the schema lacks
  is an error, so a field is not dropped by mistake. A `serial` field goes on from
  the largest value stored or written.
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
- `api:crud("/orders", orders)` serves a table over HTTP. Its key follows the path,
  one segment for each key field, as in `/orders/5`. `{ only = { "get" } }` serves
  only the methods listed.

  | route | does |
  | --- | --- |
  | `GET /orders` | the rows, in the format `Accept` asks for; `limit` and `offset` page them |
  | `GET /orders/5` | the row, or 404 |
  | `POST /orders` | adds the row or rows of the body in one transaction: 201 with them, or 409 if a key is taken |
  | `PUT /orders/5` | adds or replaces the row |
  | `PATCH /orders/5` | changes the fields the body gives, or 404 |
  | `DELETE /orders/5` | removes the row: 204, or 404 |

  A row that does not fit the schema gets 422, and a body whose key differs from
  the path's gets 400.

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
- A commit is in the store's log before the write returns, and `{ sync = "commit" }`,
  the default, waits for the disk too. While hawk serves, the commits of requests
  that arrive together share one wait, and no response is sent before the commits
  made for it are on the disk. With `{ sync = "none" }`, the system writes it
  when it will, so a crash of the machine can lose the last commits. A program that
  stops part way loses no commit either way: the log is replayed when the store is
  next opened.
- A table can be larger than memory. Its rows are kept in pages, and pages that have
  not changed since they were written share `--memory` with snapshots.

## Formats

The format of a file comes from its extension: `.csv`, or `.json`, `.jsonl` and
`.ndjson`, or `.txt` and `.log`. Anything else is text. Standard input is JSON if it
starts with a JSON object or array, and otherwise text, so CSV on standard input needs
`-i csv`. `-i` sets the input format and `-o` the format of standard output, which is
otherwise the format of the input.

A file or standard input compressed with gzip or zstd is read as what it holds, and
a file named `orders.csv.gz` or `orders.csv.zst` is CSV. Compressed standard input
needs `-i` to say its format. `--comment '#'` or `comment = "#"` leaves out the lines
of CSV, TSV or text that start with its text, before the header row too. A line
inside a quoted field of CSV is not left out.

**Text.** Each line is a row, and its fields are divided by runs of spaces and tabs,
as in awk. `-F` or the `separator` option gives what divides them instead: one
character is itself, `\t` is a tab, and anything longer is a regular expression, so
`-F '[,;] *'` divides at a comma or a semicolon and the spaces after it. Two
separators in a row then hold an empty field, which reads as `nil`.

- `--widths 8,10,4` or `widths = { 8, 10, 4 }` reads fields at fixed places: the first
  eight characters, the next ten, the next four. Each is read without the spaces
  around it, and the rest of the line is ignored.
- `-R` or the `record` option gives what ends a row in place of a line break, written
  as `-F` is. Empty, as in `-R ''`, makes a row of each block of lines between empty
  lines, and the line breaks inside it divide fields as spaces do. The input is then
  read whole before its first row.

Fields are read by position:

```lua
where "r[3] > 1" { 1, 4 }
select { user = 1, line = 0 }
where "r[0]:find('error')"
```

- Position `0` is the whole line, for a row that is still the line it was read as.
  For any other row it is the row as one value: an array, or an object if its columns
  have names.
- A row that is not changed is written back as it was read, with its own spacing. Any
  other row is written with a separator between fields, and nothing is quoted. The
  separator is the one given with `-O` or `write { separator = }`, or else the one
  the text was read with (`-F`), or else a space. `-O '\t'` is a tab.
- There is no header row unless `-H` (`--header`) or `header = true` says so. The first line
  then names the columns, as for CSV, and the last column takes the rest of a line
  that has more fields, so `ps aux | hawk -H '{ "PID", "COMMAND" }'` gives each
  command with its arguments.
- Text output has a line of column names only when its source was said to have a
  header row. Naming a column, as in `{ user = 1 }`, does not add one.
- Numbers are recognised as for CSV.

**TSV.** `-i tsv`, `-o tsv` and files named `.tsv` are CSV with a tab between
fields.

**CSV.** The first row is a header unless `--no-header` or `header = false` says otherwise. An
empty field reads as `nil`. Numbers are recognised when a program reads a
field, and when a field is written as JSON, so `7.0` becomes `7`. Digits padded with zeros, such as `007` or `-01`, are text
everywhere, as they are an identifier more often than a quantity; `cast` makes a
number of one. A field that is only
passed through to CSV is written back unchanged.

- `-F ';'` or `separator = ";"` divides fields at another character, and `-F '\t'`
  at a tab. CSV is written with the character it was read with, unless `-O` or
  `write { separator = }` gives another.
- `--no-output-header` or `write { header = false }` writes CSV, TSV and text without a
  header row.
- A row with more or fewer fields than the header has columns is counted, and the
  count is given on standard error once the input ends. A missing field is null, and
  a field past the last column has no name, so only a row passed through unchanged
  keeps it. `--ragged ignore` or `ragged = "ignore"` says nothing, and
  `--ragged error` stops at the first such row. A stream that stops before its input
  ends, as `head` does, warns without the count. Without a header row, rows may have
  any number of fields.

**Exit status.** `-e` makes the exit status 1 when no row is written to standard
output, or the last one is a single value that is null or false, for use in a shell
test: `if hawk -e 'where |status == "failed"|' jobs.json >/dev/null; then ...`.

**JSON.** `-S` writes the keys of every object in order, in YAML too, so that two
outputs can be compared. `--color` is `auto`, `always` or `never`; `auto` colours JSON
and YAML on a terminal unless `NO_COLOR` is set. Output is one row to a line. `--pretty` indents each row over several
lines, which is the default when `-o json` writes to a terminal, and `--compact`
keeps one line there. An input holds any number of documents, each on one line or spanning many.
A document is a row, and one that is a plain value such as `3` or `"x"` is a row of
one field. A document that is an array of objects or arrays is read one
element at a time, each a row. Rows nested deeper are named with
`source("data.json", { rows = "data.orders" })`. A path can cross arrays and
objects, and the rows are read one at a time however large the document is:

| Path | Rows |
| --- | --- |
| `data.orders` | the items of the array at `data.orders`, or the one value there |
| `data[].items[]` | each item of `items`, in each item of `data` |
| `users.*` | each value of the object `users`, with its key in a column called `key` |

`source(file, { rows = "users.*", key = "id" })` names that column `id`. A value that
is not an object gives a row of `key` and `value`. YAML takes the same paths. If no document of a file has anything
at that path, it is an error. Output is one row per line.

Nested values are Lua tables, with arrays starting at 1:

```lua
where "customer.country == 'UK' and items[2].qty > 1"
where |#items > 3|
select { "id", "customer.country", last = "items[-1].sku" }
select { id = "id", size = |{ w = width, h = height }| }
```

- A string in `select` may be a path. Its column is named after the last key, so
  `"customer.country"` gives `country`. A key that matches the whole string wins.
- A row that is an array is read by position: `r[1]`.
- A computed column may return a table. One with the keys `1..n` is written as an
  array, and any other as an object with its keys in the order they were added.
- Functions for nested values:

  | Function | Gives |
  | --- | --- |
  | `json.encode(v)`, `json.encode(v, true)` | the JSON text of a value, on one line or indented |
  | `json.decode(text)` | the value that JSON text holds |
  | `get(v, "a.b[2]")` | the value at a path, or nil. `[-1]` is the last item |
  | `set(v, "a.b", x)` | `v`, with the value at the path set. Missing objects on the way are made |
  | `del(v, "a.b")` | `v`, with the value at the path removed |
  | `walk(v, f)` | a copy with `f` applied to every value inside, innermost first, then to the whole |
  | `paths(v)` | the path of every value inside: `{ "a", "a.b", "a.b[1]" }` |
  | `keys(v)`, `values(v)` | the keys, or the values, as an array |
  | `entries(v)`, `object(list)` | an array of `{ key =, value = }`, and the object made from one |
  | `object.merge(a, b, ...)` | a new object in which later arguments win. Objects under the same key are merged |
  | `list.map(a, f)`, `list.filter(a, f)` | an array of `f(item)`, and of the items `f` accepts |
  | `list.flatten(a)`, `list.flatten(a, 1)` | the items of the arrays inside, at every depth or to a depth |
  | `list.unique(a)`, `list.reverse(a)`, `list.sort(a)` | a copy without repeats, reversed, or sorted |
  | `list.slice(a, 2, -1)` | the items from one position to another |
  | `list.sum(a)`, `list.concat(a, b)` | the total, and one array of several |
  | `list.index(a, x)`, `list.contains(a, x)` | where an item is, and whether it is there |

  `set` and `del` change the value they are given, so they belong in an `update`
  function: `update(function(r) del(r, "meta.internal") end)`. A function held in a
  table, such as `list.map`, takes a lambda in brackets: `list.map(tags, |t => t:upper()|)`.
- `print(...)` and `io.write(...)` write to standard output in order with the rows
  written there, so a line printed while row 5 is processed comes after row 4. What
  `begin` prints comes first and what `finish` prints comes last.
- `exit(status)`, or `os.exit(status)`, ends the run. While rows are being read, the
  rows read so far are passed through the rest of the program, `finish` functions
  run, and the outputs are written. Once the input has ended, it stops the run where
  it is. hawk then ends with that status.
- `pairs(r)` goes over the fields of a row. A null field is left out.
- Bytes of an input that are not UTF-8 are read as U+FFFD, the replacement
  character, with a warning on standard error.
- A typed value equals a number, or text, that it can be compared with:
  `decimal("1.50") == 1.5` is true. Where the two cannot be compared, `==` is an
  error, so a date is compared with a date: `r.day == date("2024-03-01")`. A decimal
  of up to 16 digits is a number to Lua, so like any number it is simply not equal to
  text: `price == "2.50"` is false.
- A null field of a row reads as `nil`. A null inside an array or object reads as
  `null`, which is not `nil` and counts as true in a condition, so test it with
  `r.tags[2] == null`. Arrays, empty arrays and nulls inside them are written back as
  they were read. `array()` makes a new empty array, and `array { 1, 2 }` marks a table
  as one; a plain `{}` is written as an object.
- Inside `update`, setting a field to `nil` removes it, and setting it to `null`
  writes a null. A row read from CSV or text keeps all its columns, so there `nil`
  leaves the field empty. `has(r, "note")` says whether a row or a table has a field,
  even one that holds a null.
- `write("orders.json")` on a stream that reads `orders.json` changes the file in
  place. The rows go to a temporary file beside it, which takes its place when the
  run ends. If the run fails, the file is left as it was.
- Written as CSV, the columns are the keys of the first row, unless `expect` or
  `select` sets them. A later row that lacks one of them has an empty field, and one
  with a key that is not among them is an error. A nested value is written as JSON
  text.

## Numbers

A number in the data is one of three kinds, by how it is written:

| Written | Kind | Arithmetic |
| --- | --- | --- |
| `42` | integer | exact |
| `2.50` | `decimal` | exact, at any size |
| `1e3`, `2.5E-7` | float | binary floating point |

- A decimal keeps its digits, so `2.50` is written back as `2.50`, and `0.1 + 0.2` on
  two columns is `0.3`. A result has the decimal places its working gives:
  `4 * 2.5` is `10.0`, and a sum of prices with two places has two.
- A decimal that meets a plain number gives a decimal: `price * 0.1` is exact. Two
  plain numbers in a program are Lua's own, so `0.1 + 0.2` written out in full is the
  float `0.30000000000000004`, and `qty / 3` on an integer column is a float.
  `decimal(qty) / 3` is a decimal.
- A division that does not come out is rounded to 34 significant digits, so an
  average may be `2.666666666666666666666666666666667`. `format(value, nil, 2)`
  rounds for display.
- `//`, `%` and `^` with a whole power are exact. Lua's own functions, such as
  `math.sqrt()`, `math.floor()` and `string.format("%.2f", price)`, take a decimal as
  the nearest float, and `tonumber(price)` gives that float, or an integer for a
  decimal with nothing after the point. `math.abs()`, `math.max()` and `math.min()`
  keep a decimal.
- `type(price)` is `number` for a decimal of up to 16 digits and `userdata` for a
  longer one. `math.type(price)` is `decimal` for the first, and `price.kind` is
  `decimal` for both.
- Decimals, integers and floats compare and group by value: `7`, `7.0` and `7.00` are
  one group.
- As a key of a Lua table, a decimal of up to 16 digits is found by any decimal equal
  to it and by an equal integer: `t[2.50]` is `t[2.5]`, and `t[3.00]` is `t[3]`. A
  float does not find it, and a longer decimal is a key only as itself: use
  `tostring(price)` as the key for those.
- YAML input gives a number as a float before hawk sees it, so `1.10` there is read
  as `1.1`. JSON, CSV and text keep it as written. SQLite `REAL` columns are floats.

## Missing values

A field that a row lacks is `nil`, and so is an empty CSV field. In hawk, indexing
`nil` gives `nil`, and `<`, `<=`, `>` and `>=` with `nil` are false. So
Ordering text against a number with `<`, `<=`, `>` or `>=` is false, so
`where "qty > 1"` skips a row whose `qty` is `n/a`.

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
