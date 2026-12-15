"""DML benchmark: hawk stores against SQLite, PostgreSQL and DuckDB.

Every system runs the same phases on the same table, on the same disk:
  orders(id integer primary key, name text, qty integer, price float)
"""
import os, shutil, subprocess, sys, time

ROOT = sys.argv[1]  # a directory on the disk under test
HAWK = sys.argv[2]
SYSTEMS = sys.argv[3].split(",") if len(sys.argv) > 3 else ["hawk", "sqlite", "postgres", "duckdb"]
N = 200_000         # rows of the bulk insert
P = 20_000          # rows of each point phase
D = 1_000           # durable single-row commits
U = 20_000          # unsynced single-row commits

def row(i):
    return (i, f"customer {i % 977}", i % 50, (i % 1000) / 10)

POINT_UPDATES = [i * 7 for i in range(1, P + 1)]            # existing ids, spread out
UPSERTS = list(range(N - P // 2 + 1, N + P // 2 + 1))        # half exist, half new
POINT_DELETES = [i * 9 + 1 for i in range(1, P + 1)]
COMMITS = list(range(10_000_000, 10_000_000 + D))
UNSYNCED = list(range(20_000_000, 20_000_000 + U))

PHASES = [
    ("bulk insert",      f"{N} rows, one transaction"),
    ("point update",     f"{P} updates by key, one transaction"),
    ("filtered update",  "qty = qty + 1 where qty % 10 = 0, ~10% of rows"),
    ("upsert",           f"{P} rows, half new, one transaction"),
    ("point delete",     f"{P} deletes by key, one transaction"),
    ("filtered delete",  "where id % 3 = 0, ~1/3 of rows"),
    ("durable commits",  f"{D} single-row inserts, each committed and synced"),
    ("unsynced commits", f"{U} single-row inserts, each committed, no sync"),
]

def fresh(path):
    shutil.rmtree(path, ignore_errors=True)
    os.makedirs(path)

# hawk ------------------------------------------------------------------------

HEAD = """
local s = schema({ id = types.integer, name = types.text, qty = types.integer, price = types.number }, { key = "id" })
local shop = store("%s", { sync = "%s" })
local t = shop:table("orders", s)
"""

def lua_list(name, ids):
    return f"local {name} = {{{','.join(map(str, ids))}}}\n"

ROW = 'local function row(i) return { id = i, name = "customer " .. (i % 977), qty = i % 50, price = (i % 1000) / 10 } end\n'

# Each phase is (setup, work); the setup alone, timed as a baseline, is subtracted.
HAWK_PHASES = {
    "bulk insert": (ROW, f"""
local rows = {{}}
for i = 1, {N} do rows[i] = row(i) end
t:insert(rows)
"""),
    "point update": (lua_list("ids", POINT_UPDATES), """
shop:transaction(function()
  for _, id in ipairs(ids) do t:update { id = id, qty = 99 } end
end)
"""),
    "filtered update": ("", "t:update(|qty % 10 == 0|, { qty = |qty + 1| })\n"),
    "upsert": (ROW + lua_list("ids", UPSERTS), """
local rows = {}
for n, id in ipairs(ids) do local r = row(id); r.qty = 7; rows[n] = r end
t:upsert(rows)
"""),
    "point delete": (lua_list("ids", POINT_DELETES), """
shop:transaction(function()
  for _, id in ipairs(ids) do t:delete(id) end
end)
"""),
    "filtered delete": ("", "t:delete(|r => r.id % 3 == 0|)\n"),
    "durable commits": (ROW + lua_list("ids", COMMITS), "for _, id in ipairs(ids) do t:insert(row(id)) end\n"),
    "unsynced commits": (ROW + lua_list("ids", UNSYNCED), "for _, id in ipairs(ids) do t:insert(row(id)) end\n"),
}

def hawk_run(directory, body, sync):
    path = os.path.join(ROOT, "phase.lua")
    with open(path, "w") as f:
        f.write(HEAD % (directory, sync) + body)
    start = time.perf_counter()
    subprocess.run([HAWK, "-f", path], check=True, stdin=subprocess.DEVNULL)
    return time.perf_counter() - start

def hawk():
    directory = os.path.join(ROOT, "hawk")
    fresh(directory)
    results = {}
    for name, _ in PHASES:
        setup, work = HAWK_PHASES[name]
        sync = "none" if name == "unsynced commits" else "commit"
        base = min(hawk_run(directory, setup, sync) for _ in range(3))
        results[name] = hawk_run(directory, setup + work, sync) - base
    final = os.path.join(ROOT, "final.lua")
    open(final, "w").write(HEAD % (directory, "commit") + 't:rows():select { n = count(), q = sum("qty") }:write()\n')
    count = subprocess.run([HAWK, "-f", final], capture_output=True, check=True, stdin=subprocess.DEVNULL)
    print("hawk final:", count.stdout.decode().strip(), file=sys.stderr)
    return results

# SQL -------------------------------------------------------------------------

def sql_phases(conn, execute, executemany, begin, commit, sync_off, placeholder):
    q = lambda sql: sql.replace("?", placeholder)
    results = {}
    def timed(name, work):
        start = time.perf_counter()
        work()
        results[name] = time.perf_counter() - start
    def tx(work):
        def run():
            begin(); work(); commit()
        return run
    timed("bulk insert", tx(lambda: executemany(q("insert into orders values (?, ?, ?, ?)"), [row(i) for i in range(1, N + 1)])))
    timed("point update", tx(lambda: executemany(q("update orders set qty = 99 where id = ?"), [(i,) for i in POINT_UPDATES])))
    timed("filtered update", tx(lambda: execute("update orders set qty = qty + 1 where qty % 10 = 0")))
    upserts = [(i, f"customer {i % 977}", 7, (i % 1000) / 10) for i in UPSERTS]
    timed("upsert", tx(lambda: executemany(q(
        "insert into orders values (?, ?, ?, ?) on conflict (id) do update set name = excluded.name, qty = excluded.qty, price = excluded.price"), upserts)))
    timed("point delete", tx(lambda: executemany(q("delete from orders where id = ?"), [(i,) for i in POINT_DELETES])))
    timed("filtered delete", tx(lambda: execute("delete from orders where id % 3 = 0")))
    def each(ids):
        for i in ids:
            begin(); execute(q("insert into orders values (?, ?, ?, ?)"), row(i)); commit()
    timed("durable commits", lambda: each(COMMITS))
    sync_off()
    timed("unsynced commits", lambda: each(UNSYNCED))
    print("final:", execute("select count(*), sum(qty) from orders").fetchone(), file=sys.stderr)
    return results

def sqlite():
    import sqlite3
    directory = os.path.join(ROOT, "sqlite")
    fresh(directory)
    conn = sqlite3.connect(os.path.join(directory, "shop.db"), isolation_level=None)
    conn.execute("pragma journal_mode = wal")
    conn.execute("pragma synchronous = full")
    conn.execute("create table orders (id integer primary key, name text, qty integer, price real)")
    results = sql_phases(conn,
        lambda sql, args=(): conn.execute(sql, args),
        conn.executemany,
        lambda: conn.execute("begin"), lambda: conn.execute("commit"),
        lambda: conn.execute("pragma synchronous = off"), "?")
    conn.close()
    return results

def postgres():
    import psycopg
    directory = os.path.join(ROOT, "postgres")
    fresh(directory)
    subprocess.run(["initdb", "-D", directory, "-U", "bench", "--no-sync"], check=True, capture_output=True)
    subprocess.run(["pg_ctl", "-D", directory, "-l", os.path.join(ROOT, "pg.log"), "-w", "start",
                    "-o", f"-k {directory} -c listen_addresses=''"], check=True, capture_output=True)
    try:
        conn = psycopg.connect(host=directory, user="bench", dbname="postgres", autocommit=True)
        conn.execute("create table orders (id integer primary key, name text, qty integer, price float8)")
        cur = conn.cursor()
        results = sql_phases(conn,
            lambda sql, args=None: cur.execute(sql, args),
            cur.executemany,
            lambda: cur.execute("begin"), lambda: cur.execute("commit"),
            lambda: cur.execute("set synchronous_commit = off"), "%s")
        conn.close()
        return results
    finally:
        subprocess.run(["pg_ctl", "-D", directory, "-m", "fast", "stop"], capture_output=True)

def duckdb():
    import duckdb
    directory = os.path.join(ROOT, "duckdb")
    fresh(directory)
    conn = duckdb.connect(os.path.join(directory, "shop.duckdb"))
    conn.execute("create table orders (id integer primary key, name text, qty integer, price double)")
    results = sql_phases(conn,
        lambda sql, args=(): conn.execute(sql, args),
        conn.executemany,
        lambda: conn.execute("begin"), lambda: conn.execute("commit"),
        lambda: None, "?")
    conn.close()
    return results

RUN = {"hawk": hawk, "sqlite": sqlite, "postgres": postgres, "duckdb": duckdb}

def main():
    os.makedirs(ROOT, exist_ok=True)
    table = {}
    for system in SYSTEMS:
        print(f"running {system}...", file=sys.stderr, flush=True)
        try:
            table[system] = RUN[system]()
        except Exception as error:
            print(f"{system} failed: {error}", file=sys.stderr)
    systems = list(table)
    print("| phase | " + " | ".join(systems) + " |")
    print("| --- | " + " | ".join("---:" for _ in systems) + " |")
    for name, what in PHASES:
        cells = [f"{table[s][name] * 1000:,.0f} ms" if name in table[s] else "-" for s in systems]
        print(f"| {name}: {what} | " + " | ".join(cells) + " |")

main()
