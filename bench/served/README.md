# Served benchmarks

hawk over its own protocol and over PostgreSQL's, against other servers.

- `examples/served.rs` is the client of the OLTP part: sysbench's table of 1,000,000 rows and its
  statements, sent by the same loop to each server. `oltp.lua` is hawk's server.
- `tpch.py SYSTEM ROUNDS` runs TPC-H's 22 queries at scale 1, and keeps the answers. `cmp.py`
  compares them with PostgreSQL's. `tpch.lua` is hawk's server, and `native.py` runs three of the
  queries as programs over hawk's protocol. `mk.py` writes the schemas of every server.

`tpch.py` and `mk.py` run in a directory that has `tpch.duckdb`, made by DuckDB's
`call dbgen(sf=1)`, its tables as files in `tpch/` and `parts/`, and its queries as `q/1.sql` to
`q/22.sql`.

| Server | Settings besides the defaults |
| --- | --- |
| hawk | `sync = "commit"` |
| PostgreSQL | `shared_buffers` 4 GB, `work_mem` 256 MB, `max_wal_size` 8 GB |
| MySQL | buffer pool 4 GB, redo log 4 GB, no binary log, sort and join buffers 64 MB |
| Redis | `appendonly yes`, `appendfsync always` |
| DuckDB, ClickHouse | none |

Run one server at a time, on a disk that is not a `tmpfs`, with nothing else running.
