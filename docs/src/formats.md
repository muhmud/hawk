# Formats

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
- A quoted field that is never closed would take in the rest of the input, so it is
  an error that gives the line its quote opens on. The rows before it may already be
  written. A quote that does not start a field, as in `ab"c`, is part of the text.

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


## Format details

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
    replaced the function or a column is called `math` or `string`. A lambda may read
    locals of the program that hold a number, text, a boolean, nil, or any kind in
    [types](types.md) but money and enums, as in `local min = 5; where |qty > min|`,
    unless another function assigns the local, as
    its value may then change from row to row. It may also make a value of those kinds
    from text or a number, as in `|day >= date("2024-03-01")|`, and do arithmetic on
    them, as in `|seen >= start - days(7)|`. A column called `date`
    hides the type from a lambda that names no row, so write
    `|r => r.date >= date("2024-03-01")|` there. Anything else, such as a call of another
    function, a field of a table or a `<const>` local, is worked out row by row as for
    any other format. A row with a null in a column that is read, or a
    decimal too long for a number, is left to Lua on its own, as is a decimal that
    meets `//`, `%`, `^`, `..` or one of those functions. The results are the same
    either way. `--explain` names on standard error each lambda that Lua runs, and
    why, e.g. ``|a > seen| runs in Lua, as it reads `seen`, a local that may change
    while the stream runs``.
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
