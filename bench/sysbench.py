"""sysbench's OLTP workloads, run by hawk and SQLite, each embedded in one process.

Usage: sysbench.py ROOT HAWK [systems]
  ROOT     a directory on the disk under test
  HAWK     the hawk binary
  systems  comma-separated, of hawk and sqlite; both by default

The table, queries and transactions are those of sysbench 1.0's oltp_*.lua, with one
table, a range size of 100 and uniform random ids:
  sbtest1(id integer primary key, k integer, c char(120), pad char(60)), index on k
  c    10 groups of 11 random digits, joined by "-"
  pad  5 such groups

Each workload starts from a copy of the same prepared table, and runs a fixed number
of events on one thread. An event is one of sysbench's: a transaction for read_only,
write_only and read_write, and one autocommitted statement for the rest. Hawk runs
each workload as a Lua program, timed from outside, less a run that opens the store
and runs no events. SQLite runs from Python's sqlite3, with its statements prepared
once and cached. Both draw their ids and strings at random in the timed loop.

BENCH_ROWS sets the rows of the table, 1,000,000 by default. BENCH_SYNC is "commit",
the default, for a sync at each commit, or "none" for none: hawk's `sync`, and
SQLite's `synchronous = full` or `off`, in WAL mode.
"""
import os, random, shutil, sqlite3, subprocess, sys, time

ROOT = sys.argv[1]
HAWK = sys.argv[2]
SYSTEMS = sys.argv[3].split(",") if len(sys.argv) > 3 else ["hawk", "sqlite"]
N = int(os.environ.get("BENCH_ROWS", 1_000_000))
SYNC = os.environ.get("BENCH_SYNC", "commit")
RANGE = 100
SEED = 7

# name: (events, reads per event, writes per event, what an event is)
WORKLOADS = {
    "oltp_point_select":      (200_000, 1, 0, "a select of c by id"),
    "oltp_read_only":         (10_000, 14, 0, "10 point selects and 4 range selects, in a transaction"),
    "oltp_write_only":        (4_000, 0, 4, "an update of k, of c, a delete and an insert, in a transaction"),
    "oltp_read_write":        (4_000, 14, 4, "read_only's selects and write_only's writes, in a transaction"),
    "oltp_update_index":      (10_000, 0, 1, "k = k + 1 by id"),
    "oltp_update_non_index":  (10_000, 0, 1, "a new c by id"),
    "oltp_insert":            (10_000, 0, 1, "an insert of a new id"),
    "oltp_delete":            (10_000, 0, 1, "a delete by id"),
}

def fresh(path):
    shutil.rmtree(path, ignore_errors=True)
    os.makedirs(path)

def copy(source, target):
    shutil.rmtree(target, ignore_errors=True)
    shutil.copytree(source, target)

# hawk ------------------------------------------------------------------------

HEAD = f"""
local shop = store("%s", {{ sync = "%s" }})
local t = shop:table("sbtest1", schema(
  {{ id = types.integer, k = types.integer, c = types.text, pad = types.text }},
  {{ key = "id", index = {{ "k" }} }}))
local N, RANGE = {N}, {RANGE}
local random = math.random
local function digits(groups)
  local parts = {{}}
  for g = 1, groups do parts[g] = string.format("%%011d", random(0, 99999999999)) end
  return table.concat(parts, "-")
end
local function id() return random(1, N) end
"""

PREPARE = """
math.randomseed(%d)
local rows = {}
for i = 1, N do rows[i] = { id = i, k = random(1, N), c = digits(10), pad = digits(5) } end
t:insert(rows)
""" % SEED

# A string `where` is planned as a range of keys, which a lambda reading a local is not.
QUERIES = """
local function ranged() local lo = id(); return "id >= " .. lo .. " and id <= " .. (lo + RANGE - 1) end
local function point_select() local r = t:get(id()); return r and r.c end
local function reads()
  for _ = 1, 10 do point_select() end
  t:rows():where(ranged()):each(function(r) return r.c end)
  t:rows():where(ranged()):select { s = sum("k") }:each(function() end)
  t:rows():where(ranged()):select { "c" }:sort { "c" }:each(function() end)
  t:rows():where(ranged()):select { "c" }:distinct():sort { "c" }:each(function() end)
end
local function update_index()
  local i = id()
  local r = t:get(i)
  if r then t:update { id = i, k = r.k + 1 } end
end
local function update_non_index()
  local i = id()
  if t:get(i) then t:update { id = i, c = digits(10) } end
end
local function delete_insert()
  local i = id()
  t:delete(i)
  t:insert { id = i, k = random(1, N), c = digits(10), pad = digits(5) }
end
local function writes() update_index(); update_non_index(); delete_insert() end
local inserted = N
"""

HAWK_EVENTS = {
    "oltp_point_select": "point_select()",
    "oltp_read_only": "shop:transaction(reads)",
    "oltp_write_only": "shop:transaction(writes)",
    "oltp_read_write": "shop:transaction(function() reads(); writes() end)",
    "oltp_update_index": "update_index()",
    "oltp_update_non_index": "update_non_index()",
    "oltp_insert": "inserted = inserted + 1; t:insert { id = inserted, k = random(1, N), c = digits(10), pad = digits(5) }",
    "oltp_delete": "t:delete(id())",
}

def hawk_run(directory, body):
    path = os.path.join(ROOT, "workload.lua")
    with open(path, "w") as f:
        f.write(HEAD % (directory, SYNC) + body)
    start = time.perf_counter()
    subprocess.run([HAWK, "-f", path], check=True, stdin=subprocess.DEVNULL)
    return time.perf_counter() - start

def hawk():
    prepared = os.path.join(ROOT, "hawk-prepared")
    fresh(prepared)
    took = hawk_run(prepared, PREPARE)
    print(f"hawk prepared {N} rows in {took:.1f} s", file=sys.stderr, flush=True)
    directory = os.path.join(ROOT, "hawk")
    results = {}
    for name, (events, *_) in WORKLOADS.items():
        setup = QUERIES + f"math.randomseed({SEED})\nt:get(1)\n"
        work = f"for _ = 1, {events} do {HAWK_EVENTS[name]} end\n"
        copy(prepared, directory)
        base = min(hawk_run(directory, setup) for _ in range(3))
        copy(prepared, directory)
        results[name] = hawk_run(directory, setup + work) - base
        print(f"  {name}: {results[name]:.2f} s", file=sys.stderr, flush=True)
    return results

# SQLite ----------------------------------------------------------------------

def digits(groups):
    return "-".join(f"{random.randint(0, 99999999999):011d}" for _ in range(groups))

def sqlite_connect(path):
    conn = sqlite3.connect(path, isolation_level=None, cached_statements=64)
    conn.execute("pragma journal_mode = wal")
    conn.execute(f"pragma synchronous = {'full' if SYNC == 'commit' else 'off'}")
    return conn

def sqlite_workload(conn, name, events):
    x = conn.execute
    def uid():
        return random.randint(1, N)
    def point_select():
        x("select c from sbtest1 where id = ?", (uid(),)).fetchone()
    def reads():
        for _ in range(10):
            point_select()
        lo = uid(); x("select c from sbtest1 where id between ? and ?", (lo, lo + RANGE - 1)).fetchall()
        lo = uid(); x("select sum(k) from sbtest1 where id between ? and ?", (lo, lo + RANGE - 1)).fetchall()
        lo = uid(); x("select c from sbtest1 where id between ? and ? order by c", (lo, lo + RANGE - 1)).fetchall()
        lo = uid(); x("select distinct c from sbtest1 where id between ? and ? order by c", (lo, lo + RANGE - 1)).fetchall()
    def update_index():
        x("update sbtest1 set k = k + 1 where id = ?", (uid(),))
    def update_non_index():
        x("update sbtest1 set c = ? where id = ?", (digits(10), uid()))
    def delete_insert():
        i = uid()
        x("delete from sbtest1 where id = ?", (i,))
        x("insert into sbtest1 (id, k, c, pad) values (?, ?, ?, ?)", (i, uid(), digits(10), digits(5)))
    def writes():
        update_index(); update_non_index(); delete_insert()
    def tx(work):
        def run():
            x("begin"); work(); x("commit")
        return run
    inserted = [N]
    def insert():
        inserted[0] += 1
        x("insert into sbtest1 (id, k, c, pad) values (?, ?, ?, ?)", (inserted[0], uid(), digits(10), digits(5)))
    event = {
        "oltp_point_select": point_select,
        "oltp_read_only": tx(reads),
        "oltp_write_only": tx(writes),
        "oltp_read_write": tx(lambda: (reads(), writes())),
        "oltp_update_index": update_index,
        "oltp_update_non_index": update_non_index,
        "oltp_insert": insert,
        "oltp_delete": lambda: x("delete from sbtest1 where id = ?", (uid(),)),
    }[name]
    random.seed(SEED)
    start = time.perf_counter()
    for _ in range(events):
        event()
    return time.perf_counter() - start

def sqlite():
    prepared = os.path.join(ROOT, "sqlite-prepared")
    fresh(prepared)
    start = time.perf_counter()
    conn = sqlite_connect(os.path.join(prepared, "sbtest.db"))
    conn.execute("create table sbtest1 (id integer primary key, k integer not null default 0, "
                 "c char(120) not null default '', pad char(60) not null default '')")
    random.seed(SEED)
    conn.execute("begin")
    conn.executemany("insert into sbtest1 values (?, ?, ?, ?)",
                     ((i, random.randint(1, N), digits(10), digits(5)) for i in range(1, N + 1)))
    conn.execute("commit")
    conn.execute("create index k_1 on sbtest1 (k)")
    conn.execute("pragma wal_checkpoint(truncate)")
    conn.close()
    print(f"sqlite prepared {N} rows in {time.perf_counter() - start:.1f} s", file=sys.stderr, flush=True)
    directory = os.path.join(ROOT, "sqlite")
    results = {}
    for name, (events, *_) in WORKLOADS.items():
        copy(prepared, directory)
        conn = sqlite_connect(os.path.join(directory, "sbtest.db"))
        results[name] = sqlite_workload(conn, name, events)
        conn.close()
        print(f"  {name}: {results[name]:.2f} s", file=sys.stderr, flush=True)
    return results

RUN = {"hawk": hawk, "sqlite": sqlite}

def main():
    os.makedirs(ROOT, exist_ok=True)
    table = {}
    for system in SYSTEMS:
        print(f"running {system}...", file=sys.stderr, flush=True)
        table[system] = RUN[system]()
    systems = list(table)
    print(f"{N:,} rows, sync = {SYNC}\n")
    print("| workload | events | " + " | ".join(f"{s} events/s | {s} µs/event" for s in systems) + " |")
    print("| --- | ---: | " + " | ".join("---: | ---:" for _ in systems) + " |")
    for name, (events, *_rest, what) in WORKLOADS.items():
        cells = []
        for system in systems:
            seconds = table[system][name]
            cells.append(f"{events / seconds:,.0f} | {seconds / events * 1e6:,.1f}")
        print(f"| {name} ({what}) | {events:,} | " + " | ".join(cells) + " |")

main()
