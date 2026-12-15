# hawk

**A sharp eye for your data, scripted in Lua.**

hawk is an awk for structured data. Point it at a CSV, JSON, YAML, Parquet or plain
text file, write a line of Lua, and get back exactly the rows and columns you want.

```sh
hawk -o table 'where |qty > 1| { "customer", total = |qty * price| }' orders.csv
```

```
┏━━━━━━━━━━┳━━━━━━━┓
┃ customer ┃ total ┃
┡━━━━━━━━━━╇━━━━━━━┩
│ ann      │ 19.00 │
│ ann      │ 21.25 │
│ cyd      │ 45.00 │
│ bob      │ 88.40 │
╰──────────┴───────╯
```

## Why hawk

- **One tool, many formats.** Text, CSV, TSV, JSON, YAML, TOML, XML, logfmt, `.env`,
  properties, SQLite, Excel and Parquet in; most of them out, plus drawn tables.
- **Real programs when you need them.** The language is Lua, with short lambdas
  such as `|qty * price|` for the everyday cases.
- **Query, don't just filter.** Group and aggregate, sort, join, pivot, and window
  functions like `rank()` and `lag()`.
- **Exact numbers.** `2.50` stays `2.50`, money adds up to the cent, and integer
  sums never overflow.
- **Fast on columns.** Over Parquet, simple filters and aggregates run without Lua,
  on every core, skipping the row groups that cannot match.
- **Edits that respect your files.** YAML and TOML written back to themselves keep
  their comments, quoting and layout.

## Examples

Text, awk style, with fields by position:

```sh
ps aux | hawk '{ 1, 2, 11 }'
hawk -F: 'where |r => r[3] >= 1000| { 1, 6 }' /etc/passwd
```

Group, aggregate and sort:

```sh
hawk 'select { "customer", orders = count(), spent = sum(|qty * price|) }:sort { desc "spent" }' orders.csv
```

Reach into nested JSON, and write CSV:

```sh
hawk -o csv 'where "customer.country == [[UK]]" { "id", "customer.name" }' orders.json
```

Join two files:

```sh
hawk 'input:join(source("people.csv"), "customer"):select { "id", "name", "country" }' orders.csv
```

Rank rows within each group:

```sh
hawk 'update { place = rank():window { by = "customer", order = { desc "qty" } } }' orders.csv
```

Edit a Kubernetes manifest in place, comments and all:

```sh
hawk 'update(function(r) r.spec.replicas = 5 end):write("deploy.yaml")' deploy.yaml
```

Crunch a large Parquet file on every core:

```sh
hawk -o table 'where |price > 10| { "day", revenue = sum(|price * qty|) }' sales.parquet
```

Read logs as they arrive over a socket:

```sh
hawk -i logfmt 'where |level == "error"| { "ts", "msg" }' tcp://:9000
```

Explore interactively with `hawk --repl orders.csv`, or keep a longer program in a
file and run it with `hawk -f report.lua`.

## Install

hawk is written in Rust and bundles its own Lua.

```sh
cargo install --path .     # needs a C compiler, for the bundled Lua
nix build                  # or with Nix: result/bin/hawk
```

## Learn more

The [guide](docs/guide.md) covers the language, every format and option, how
numbers and missing values behave, and what runs over columns.
