# Sorting, matching and state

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
