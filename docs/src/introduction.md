<picture>
  <source media="(prefers-color-scheme: dark)" srcset="images/banner-dark.svg">
  <img src="images/banner-light.svg" alt="hawk: a fresh, birds-eye view of data" width="460">
</picture>

hawk processes data with a short Lua program, as awk does with text. It reads and
writes text, CSV, TSV, JSON, YAML, TOML, XML, logfmt, `.env` and properties files and
Parquet, and reads SQLite databases and spreadsheets.

```sh
ps aux | hawk '{ 1, 2, 11 }'                              # text: fields by position
hawk -F: 'where |r => r[3] >= 1000| { 1, 6 }' /etc/passwd # text with a separator
hawk '{ "customer", "qty" }' orders.csv                   # select columns
hawk 'where |qty > 1| { "customer" }' orders.csv          # filter, then select
hawk --no-header '{ 2 }' data.csv                         # no header row: by position
ps aux | hawk -H '{ "PID", "COMMAND" }'                   # text with a header row
hawk 'where |customer.country == "UK"|' orders.json       # nested JSON
hawk -o csv '{ "id", "customer.name" }' orders.json       # JSON in, CSV out
hawk -u 'update |spec.replicas = 5|' deploy.yaml          # change a file in place
hawk -f report.lua                                        # a full program
```

Install it with nix, and start the REPL to try it:

```sh
nix profile install github:muhmud/hawk
hawk --repl
```

[Programs](programs.md) introduces the language. The chapters after it can be read in
any order.
