"""Store benchmark: hawk stores against SQLite, PostgreSQL, MySQL (MariaDB), DuckDB and
QuestDB, in writes and then reads.

Every system runs the same phases on the same table, on the same disk:
  orders(id integer primary key, name text, qty integer, price float)
The reads end with an index on name built and then used. BENCH_ROWS sets the rows of
the bulk insert, 200,000 by default.

Each SQL system is driven from Python, so a point read or write pays a call into the
driver, and a round trip for a server. Hawk's phases run as Lua programs in one
process each, timed from outside, less a run of the same program without its work.

QuestDB has no primary key and no DELETE. Its table is a WAL table that dedups on
(ts, id), with one constant ts, so an insert of an id there replaces it. A phase
ends once the WAL is applied, when its rows can be read. Point updates scan the
table, so they run for `QUESTDB_BUDGET` seconds and the rest is extrapolated,
marked `~`. QUESTDB names its questdb.sh.
"""
import os, shutil, socket, subprocess, sys, time

ROOT = sys.argv[1]  # a directory on the disk under test
HAWK = sys.argv[2]
SYSTEMS = sys.argv[3].split(",") if len(sys.argv) > 3 else ["hawk", "sqlite", "postgres", "mysql", "duckdb"]
QUESTDB_BUDGET = 10
ESTIMATED = set()   # (system, phase) whose time is extrapolated
MISSING = {}        # (system, phase) -> why the system cannot run it
N = int(os.environ.get("BENCH_ROWS", 200_000))  # rows of the bulk insert
P = 20_000          # rows of each point phase
D = 1_000           # durable single-row commits
U = 20_000          # unsynced single-row commits
R = 100             # key ranges of the range phase, each of RANGE keys
RANGE = 1_000
L = 2_000           # lookups by name

def row(i):
    return (i, f"customer {i % 977}", i % 50, (i % 1000) / 10)

POINT_UPDATES = [i * 7 for i in range(1, P + 1)]            # existing ids, spread out
UPSERTS = list(range(N - P // 2 + 1, N + P // 2 + 1))        # half exist, half new
POINT_DELETES = [i * 9 + 1 for i in range(1, P + 1)]
COMMITS = list(range(10_000_000, 10_000_000 + D))
UNSYNCED = list(range(20_000_000, 20_000_000 + U))
POINT_READS = [i * 7 + 3 for i in range(1, P + 1)]          # some deleted, the same for all
RANGES = [(i * (N // R) + 1, i * (N // R) + 1 + RANGE) for i in range(R)]
NAMES = [f"customer {i % 977}" for i in range(L)]

PHASES = [
    ("bulk insert",      f"{N} rows, one transaction"),
    ("point update",     f"{P} updates by key, one transaction"),
    ("filtered update",  "qty = qty + 1 where qty % 10 = 0, ~10% of rows"),
    ("upsert",           f"{P} rows, half new, one transaction"),
    ("point delete",     f"{P} deletes by key, one transaction"),
    ("filtered delete",  "where id % 3 = 0, ~1/3 of rows"),
    ("durable commits",  f"{D} single-row inserts, each committed and synced"),
    ("unsynced commits", f"{U} single-row inserts, each committed, no sync"),
    ("point read",       f"{P} reads by key"),
    ("range read",       f"{R} sums of qty over {RANGE} consecutive keys"),
    ("group",            "count and sum of qty by name, 977 names"),
    ("create index",     "an index on name"),
    ("index read",       f"{L} sums of qty by name, by the index"),
]

def fresh(path):
    shutil.rmtree(path, ignore_errors=True)
    os.makedirs(path)

# hawk ------------------------------------------------------------------------

HEAD = """
local s = schema({ id = types.integer, name = types.text, qty = types.integer, price = types.number }, { key = "id"%s })
local shop = store("%s", { sync = "%s" })
local t = shop:table("orders", s)
"""
INDEXED = ', index = { "name" }'
# The phases from "create index" on run with the index declared.
AFTER_INDEX = ["create index", "index read"]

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
    "point read": (lua_list("ids", POINT_READS), """
local s = 0
for _, id in ipairs(ids) do local r = t:get(id); if r then s = s + r.qty end end
"""),
    # A lambda's constants are written in, as one that names a Lua local is not planned.
    "range read": ("local s = 0\n", "".join(
        f"t:rows():where(|id >= {lo} and id < {hi}|):each(function(r) s = s + r.qty end)\n" for lo, hi in RANGES)),
    "group": ("", 't:rows():select { "name", n = count(), q = sum("qty") }:each(function() end)\n'),
    "create index": ("", ""),
    "index read": ("local s = 0\n", "".join(
        f't:rows():where(|name == "{name}"|):each(function(r) s = s + r.qty end)\n' for name in NAMES)),
}

def hawk_run(directory, body, sync, indexed=False):
    path = os.path.join(ROOT, "phase.lua")
    with open(path, "w") as f:
        f.write(HEAD % (INDEXED if indexed else "", directory, sync) + body)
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
        indexed = name in AFTER_INDEX
        # Building the index is declaring it, so its baseline is a run without it.
        base_indexed = indexed and name != "create index"
        base = min(hawk_run(directory, setup, sync, base_indexed) for _ in range(3))
        results[name] = hawk_run(directory, setup + work, sync, indexed) - base
    final = os.path.join(ROOT, "final.lua")
    open(final, "w").write(HEAD % (INDEXED, directory, "commit") + 't:rows():select { n = count(), q = sum("qty") }:write()\n')
    count = subprocess.run([HAWK, "-f", final], capture_output=True, check=True, stdin=subprocess.DEVNULL)
    print("hawk final:", count.stdout.decode().strip(), file=sys.stderr)
    return results

# SQL -------------------------------------------------------------------------

UPSERT = "insert into orders values (?, ?, ?, ?) on conflict (id) do update set name = excluded.name, qty = excluded.qty, price = excluded.price"

def sql_phases(conn, execute, executemany, begin, commit, sync_off, placeholder, upsert=UPSERT):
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
    timed("upsert", tx(lambda: executemany(q(upsert), upserts)))
    timed("point delete", tx(lambda: executemany(q("delete from orders where id = ?"), [(i,) for i in POINT_DELETES])))
    timed("filtered delete", tx(lambda: execute("delete from orders where id % 3 = 0")))
    def each(ids):
        for i in ids:
            begin(); execute(q("insert into orders values (?, ?, ?, ?)"), row(i)); commit()
    timed("durable commits", lambda: each(COMMITS))
    sync_off()
    timed("unsynced commits", lambda: each(UNSYNCED))
    def point_reads():
        s = 0
        for i in POINT_READS:
            found = execute(q("select qty from orders where id = ?"), (i,)).fetchone()
            if found:
                s += found[0]
    timed("point read", point_reads)
    def ranges():
        for lo, hi in RANGES:
            execute(q("select sum(qty) from orders where id >= ? and id < ?"), (lo, hi)).fetchone()
    timed("range read", ranges)
    timed("group", lambda: execute("select name, count(*), sum(qty) from orders group by name").fetchall())
    timed("create index", lambda: execute("create index orders_name on orders (name)"))
    def by_name():
        for name in NAMES:
            execute(q("select sum(qty) from orders where name = ?"), (name,)).fetchone()
    timed("index read", by_name)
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

def mysql():
    import getpass, pymysql
    directory = os.path.join(ROOT, "mysql")
    fresh(directory)
    socket_path = os.path.join(directory, "mysql.sock")
    subprocess.run(["mariadb-install-db", "--no-defaults", f"--datadir={directory}/data",
                    "--auth-root-authentication-method=socket", "--skip-test-db"], check=True, capture_output=True)
    server = subprocess.Popen(["mariadbd", "--no-defaults", f"--datadir={directory}/data", f"--socket={socket_path}",
                               "--skip-networking", "--skip-log-bin", "--innodb-flush-log-at-trx-commit=1",
                               f"--pid-file={directory}/mysql.pid", f"--log-error={ROOT}/mysql.log"],
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(300):
            try:
                conn = pymysql.connect(unix_socket=socket_path, user=getpass.getuser(), autocommit=True)
                break
            except pymysql.err.OperationalError:
                time.sleep(0.1)
        cur = conn.cursor()
        cur.execute("create database bench")
        cur.execute("use bench")
        cur.execute("create table orders (id integer primary key, name varchar(64), qty integer, price double) engine = innodb")
        def execute(sql, args=None):
            cur.execute(sql, args)
            return cur
        results = sql_phases(conn, execute, cur.executemany,
            lambda: cur.execute("begin"), lambda: cur.execute("commit"),
            lambda: cur.execute("set global innodb_flush_log_at_trx_commit = 2"), "%s",
            upsert="insert into orders values (?, ?, ?, ?) on duplicate key update name = values(name), qty = values(qty), price = values(price)")
        conn.close()
        return results
    finally:
        server.terminate()
        server.wait()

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

def questdb():
    import psycopg
    script = os.environ.get("QUESTDB") or shutil.which("questdb.sh")
    directory = os.path.join(ROOT, "questdb")
    fresh(directory)
    os.makedirs(os.path.join(directory, "conf"))
    def start(commit):
        with open(os.path.join(directory, "conf", "server.conf"), "w") as conf:
            conf.write("http.enabled=false\nhttp.min.enabled=false\nline.tcp.enabled=false\n"
                       "line.udp.enabled=false\ntelemetry.enabled=false\n"
                       f"pg.net.bind.to=127.0.0.1:8812\ncairo.commit.mode={commit}\n")
        subprocess.run([script, "start", "-d", directory], check=True, capture_output=True)
        for _ in range(600):
            try:
                socket.create_connection(("127.0.0.1", 8812), 0.1).close()
                break
            except OSError:
                time.sleep(0.1)
        return psycopg.connect("host=127.0.0.1 port=8812 user=admin password=quest dbname=qdb", autocommit=True)
    def stop():
        subprocess.run([script, "stop", "-d", directory], capture_output=True)
        time.sleep(2)
    insert = "insert into orders values (%s, %s, %s, %s, 0::timestamp)"
    conn = start("sync")
    try:
        x = conn.execute
        x("create table orders (id long, name varchar, qty int, price double, ts timestamp) "
          "timestamp(ts) partition by day wal dedup upsert keys(ts, id)")
        def applied():
            while True:
                sequenced, written, suspended = x(
                    "select sequencerTxn, writerTxn, suspended from wal_tables() where name = 'orders'").fetchone()
                if suspended:
                    raise RuntimeError("the WAL of orders is suspended")
                if sequenced == written:
                    return
                time.sleep(0.001)
        results = {}
        def timed(name, work):
            start_time = time.perf_counter()
            work()
            applied()
            results[name] = time.perf_counter() - start_time
        def many(rows):
            with conn.transaction(), conn.cursor() as cur:
                cur.executemany(insert, rows)
        timed("bulk insert", lambda: many([row(i) for i in range(1, N + 1)]))
        def point_updates():
            start_time = time.perf_counter()
            for done, i in enumerate(POINT_UPDATES, 1):
                x("update orders set qty = 99 where id = %s", (i,))
                if time.perf_counter() - start_time > QUESTDB_BUDGET:
                    applied()
                    results["point update"] = (time.perf_counter() - start_time) * len(POINT_UPDATES) / done
                    ESTIMATED.add(("questdb", "point update"))
                    return
            applied()
            results["point update"] = time.perf_counter() - start_time
        point_updates()
        timed("filtered update", lambda: x("update orders set qty = qty + 1 where qty % 10 = 0"))
        timed("upsert", lambda: many([(i, f"customer {i % 977}", 7, (i % 1000) / 10) for i in UPSERTS]))
        for name in ("point delete", "filtered delete", "point read", "range read", "group", "create index", "index read"):
            MISSING[("questdb", name)] = "n/a"
        timed("durable commits", lambda: [x(insert, row(i)) for i in COMMITS])
        conn.close()
        stop()
        conn = start("nosync")
        x = conn.execute
        timed("unsynced commits", lambda: [x(insert, row(i)) for i in UNSYNCED])
        print("questdb final (no deletes):", x("select count(), sum(qty) from orders").fetchone(), file=sys.stderr)
        conn.close()
        return results
    finally:
        stop()

RUN = {"hawk": hawk, "sqlite": sqlite, "postgres": postgres, "mysql": mysql, "duckdb": duckdb, "questdb": questdb}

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
        def cell(system):
            if name not in table[system]:
                return MISSING.get((system, name), "-")
            mark = "~" if (system, name) in ESTIMATED else ""
            return f"{mark}{table[system][name] * 1000:,.0f} ms"
        cells = [cell(s) for s in systems]
        print(f"| {name}: {what} | " + " | ".join(cells) + " |")

main()
