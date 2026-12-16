# Inputs and outputs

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

  - `tcp://:9000` listens on this machine alone (`127.0.0.1`), and
    `tcp://0.0.0.0:9000` on every interface.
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
