---
name: hawk
description: Query, transform and edit data files from the shell with hawk, a Lua-scripted awk for structured data. Use when asked to filter, aggregate, join, convert or change CSV, TSV, JSON, YAML, TOML, XML, logfmt, Parquet, SQLite or spreadsheet data, or columns of command output, instead of writing a Python script or chaining awk, jq and yq.
---

# hawk

hawk runs a short Lua program over rows of data. Columns are read by name, or by
1-based position for text. The full guide is at https://muhmud.github.io/hawk/.

## Output

Your output is not a terminal, so hawk writes in the input's format rather than drawing
a table. Choose a format to read: `-o json` (one object a line), `-o csv`, or
`-o table` for a human.

```sh
hawk -o json '{ "id", "total" }' orders.csv
```

## Input

The format comes from the file's extension. Standard input is JSON if it starts with
`{` or `[`, and otherwise text, so pipe CSV with `-i csv`. Text is split on spaces,
`-F:` sets the separator, and `-H` reads its first line as a header.

```sh
cat orders.csv | hawk -i csv -o json 'where |qty > 1|'
ps aux | hawk -H -o json 'where |USER == "root"| { "PID", "COMMAND" }'
hawk -F: -o csv 'where |r => r[3] >= 1000| { 1, 6 }' /etc/passwd
```

Look at a file before querying it:

```sh
hawk -o json 'head(3)' data.parquet
hawk -o json 'summarize()' data.csv
```

## Programs

- `{ ... }` selects columns. A string is a name (`"customer.name"` reads nested JSON),
  a number a position, `name = "column"` renames, and `name = |expr|` computes.
- `where |condition|` filters. `filter` is the same.
- `|qty * price|` is a lambda: free names are the row's fields. `|r => r[3] > 1|`
  names the row. Its body is one expression, or assignments divided by `;`.
- Aggregates group by the other columns:
  `{ "customer", n = count(), total = sum |qty * price| }`. Others: `avg`, `min`,
  `max`, `count_distinct`, `median`.
- Chain steps with `:`. A table on its own cannot start a chain, so write `select`:
  `select { "customer", total = sum("qty") }:sort { desc "total" }:head(5)`.
- `update { total = |qty * price| }` adds or replaces columns.
  `update |spec.replicas = 5|` assigns into the row.
- `join(source("people.json"), "customer")` joins the input to another file.
  `{ left = "customer_id", right = "id", kind = "left" }` names each side's key.
- `distinct()`, `skip(n)`, `tail(n)`, `unnest "tags"`, and `pivot`/`unpivot`.
- `source(path)` reads another file and `write(path)` writes one, in the format its
  extension names.

```sh
hawk -o json 'select { "customer", orders = count(), total = sum |qty * price| }:sort { desc "total" }' orders.csv
hawk -o csv 'join(source("customers.json"), { left = "customer_id", right = "id" }):select { "id", "name" }' orders.csv
hawk 'source("orders.csv"):where |qty > 0|:write("orders.parquet")'
```

## Changing files

`-u` writes what the program gives back into each file it read, in that file's
format. YAML and TOML keep their comments and layout. A file is replaced only if its
run succeeds.

```sh
hawk -u 'update |spec.replicas = 5|' deploy.yaml
hawk -u 'where |status ~= "cancelled"|' orders.csv
hawk -u 'update { place = rank():window { by = "customer", order = { desc("qty") } } }' orders.csv
```

## Traps

- Quote the program in single quotes, and use double quotes for Lua strings inside it.
- `==` compares and `~=` is "not equal". `where |qty = 2|` is an error.
- A misspelt column is nil, so a filter on it matches nothing. Check names with
  `head(1)` first.
- A `|` inside a lambda ends it, so a bitwise or goes in brackets: `|(flags | 4) > 0|`.
- A program that gives no stream with `-u` leaves the file empty.
