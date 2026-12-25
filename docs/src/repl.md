# The REPL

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
    | Tab | complete a name, a method after `:`, a column inside a string, a path inside `source('…'`, or a command; Tab again goes through the choices. A function or method is offered with the first sentence of its entry in the [reference](reference.md), and a method after `:` is one of what comes before it, as a table's after `shop:table("orders"):` |
    | F2, `.panel` | the help panel beside what entries gave, on or off. It shows a tip, one for each session, the entry for the name or the call the cursor is on, or else things to try, and the names entries have made, each with its kind and a stream's columns. It is on at the start, and needs a screen 90 columns wide |
    | `.mouse` | the mouse wheel scrolls what entries gave, on or off. It is on at first, so hold Shift to select text with the mouse; when off, the terminal selects text and PageUp and PageDown scroll |
    | `.vi` | vi keys on or off: Esc for normal mode, the mode in the status line; `set editing-mode vi` in `~/.inputrc` starts with them on; in normal mode `l`, Right or `$` on the last character takes the ghost text; `y`, `d` and `c` copy to the system clipboard and `p` and `P` paste from it, as Vim's `clipboard=unnamedplus` does |
    | `.log` | the last lines the servers logged; see [Serving](serving.md) |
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
  - `?name` shows the entry for a function or method in the [reference](reference.md):
    what it takes, what it gives, what it does and an example. `?` alone lists every
    name. `?orders:where` shows the method of what `orders` holds, and `?orders` lists
    the methods of what it holds. `??name` shows the parts of the guide that name it.
  - `.sample` makes the names that the examples run on: `orders` and `customers`,
    streams of a few rows, and `shop`, a store in memory with `stock`, a table, and
    `ticks`, a column table. It makes them again from the start each time.
  - An entry that gives a table of columns, such as `{ "customer", n = count() }`,
    shows those columns of the files. Any other table is shown as JSON, as are all of
    them when there are no files: `stock:get("pen")` shows
    `{"item":"pen","name":"Ballpoint pen","qty":120}`. NOTE: with files, a list of
    text, as `keys()` gives, is taken as columns.
  - `.format csv` (or `json`, `yaml`, `text`, `table`) changes how results are shown,
    as does `-o`. `.help` lists the commands, and `.quit` or Ctrl-D leaves.
  - `-f file.lua` runs a file first, to set up names.
  - Settings are read from `hawk/config.toml` in `$XDG_CONFIG_HOME`, or in
    `~/.config` when that is not set. A setting that is not known is told at the
    start, and passed over.

    ```toml
    [repl]
    panel = false   # start with the help panel hidden
    mouse = false   # the mouse selects text, as .mouse turns off
    vi = true       # vi keys, as .vi turns on; this wins over ~/.inputrc
    ```
  - Entries are remembered in `~/.hawk_history.jsonl`, an entry of several lines as
    one. Piped-in entries are remembered in `~/.hawk_history`.
