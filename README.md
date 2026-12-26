<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/src/images/banner-dark.svg">
    <img src="docs/src/images/banner-light.svg" alt="hawk: a fresh, birds-eye view of data" width="460">
  </picture>
</p>

`hawk` is currently an experiment in response to questions like these:

* Why does working with databases feel archaic?
* Why are they monolithic, and why does it feel so cool to use things like `sqlite`?
* Why do they exist in their own closed world, when I'd really like to use their power easily in my terminal?
* Why are database command line tools generally underwhelming?
* Why does it sometimes feel like I could do what a database is doing faster in my own code?

as well as thoughts like these:

* `awk` would be great if it could just understand things like `csv` and `json` out of the box,
  and didn't have so much historical baggage
* `jq` syntax is perplexing
* I need `yq` now as well
* I want a uniform language for data access, kind of like SQL, but better

## What can I do with hawk?

For starters, you can use it to replace `awk`, and you'll probably find it more intuitive to use.

If you used `awk` to get a report like this from a web log:

```sh
awk '{ bytes[$1] += $10; hits[$1]++ }
     END { for (ip in bytes) print ip, hits[ip], bytes[ip] }' access.log | sort -k3 -nr | head -3
```

you can do the same thing with `hawk`, and get the results back in a nice table (by default):

```sh
hawk '{ ip = 1, hits = count(), bytes = sum(10) }:sort { desc "bytes" }:head(3)' access.log
```

```
╭──────────┬──────┬───────╮
│ ip       │ hits │ bytes │
┝━━━━━━━━━━┿━━━━━━┿━━━━━━━┥
│ 10.0.0.1 │    3 │ 97280 │
│ 10.0.0.2 │    2 │ 20736 │
│ 10.0.0.3 │    1 │   512 │
╰──────────┴──────┴───────╯
```

If `access.log` is being updated, you can also get a `live()` view:

![A live() view of the top three IPs by bytes, updating as access.log grows](docs/src/images/live.gif)

The scripts given to `hawk` are Lua, and so can contain any kind of logic you need.

As well as text, you can run the same kinds of queries against `CSV`, `TSV`, `JSON`, `YAML`,
`TOML`, `XML`, `logfmt`, `.env` and `Parquet`.
You can read SQLite databases and Excel spreadsheets too.

For example:

```sh
hawk '|qty > 1| { "customer", total = |qty * price| }' orders.csv
```

```
╭──────────┬───────╮
│ customer │ total │
┝━━━━━━━━━━┿━━━━━━━┥
│ ann      │ 19.00 │
│ ann      │ 21.25 │
│ cyd      │ 45.00 │
│ bob      │ 88.40 │
╰──────────┴───────╯
```

## Features

- Write queries in Lua, with support for lambdas, bringing in whatever libraries
  or other functionality you need
- Use parallel, SIMD-optimized aggregation, including windowed aggregates
- Use decimals and integer sums that don't overflow
- Join on keys or on any condition of two rows, and sort, pivot, etc.
- Update CSV, JSON, YAML, TOML, etc. files, not just read them
- Use a nice, modern-looking REPL
- Serve your data as a REST API directly out of `hawk`
- Let AI assistants query your files through `hawk mcp`

## Examples

```sh
# Access fields by position
ps aux | hawk '{ 1, 2, 11 }'

# Access by field name, and then filter, sort, head
ps aux | hawk -H '|USER == "root"| { 1, 2, 3, 4 }:sort { desc(3) }:head(10)'

# Change the field separator
hawk -F: '|r => r[3] >= 1000| { 1, 6 }' /etc/passwd

# Process JSON, output CSV
hawk -o csv '|customer.country == "UK"| { "id", "customer.name" }' orders.json

# Join a CSV file to a JSON file and produce a report
hawk 'join(source("customers.json"), { customer_id = "id" })
        :select {
            country = "address.country",
            revenue = sum |qty * price|,
            orders = count() }
        :sort { desc "revenue" }' orders.csv

# Price each order at the price in effect when it was placed
hawk 'join(source("prices.csv"),
          |o, p => o.item == p.item and o.at >= p.from and o.at < p.to|)
        :select { "id", "item", total = |qty * price| }' orders.csv

# Add a rank column to an existing CSV
hawk -u 'update {
            place = rank():window { by = "customer", order = { desc("qty") } }
         }' orders.csv

# Update a Kubernetes manifest
hawk -u 'update |spec.replicas = 5|' deploy.yaml

# Crunch Parquet data in parallel
hawk '|price > 10| { "day", revenue = sum(|price * qty|) }' sales.parquet

# Read logs as they arrive over a socket
hawk -i logfmt '|level == "error"| { "ts", "msg" }' tcp://:9000
```

## Install

Install it with `nix`, and start the REPL to give it a try:

```sh
nix profile install github:muhmud/hawk
hawk --repl
```

## Use it from AI agents

### As an MCP server

`hawk mcp` lets AI tools run hawk programs over files and get data
back, as well as describe files.

Register it once for use in all your projects:

```sh
claude mcp add -s user hawk -- hawk mcp
```

### As a skill

[skills/hawk](skills/hawk/SKILL.md) is a skill that teaches an agent to use hawk in
place of a throwaway Python script. For Claude Code, install it with:

```sh
mkdir -p ~/.claude/skills/hawk
curl -sSL https://raw.githubusercontent.com/muhmud/hawk/master/skills/hawk/SKILL.md \
  -o ~/.claude/skills/hawk/SKILL.md
```

## Learn more

Check out the [guide](https://muhmud.github.io/hawk/) for the full documentation. Its source is in [docs/src](docs/src).
