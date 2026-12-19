"""Writes answers.txt: what PostgreSQL answers to each query of queries.sql, over rows.sql.

Needs psycopg, and a database to make the schema `cmp` in:

    python answers.py postgres://ann:secret@127.0.0.1:5432/scratch
"""

import sys
from pathlib import Path

import psycopg

here = Path(__file__).parent
db = psycopg.connect(sys.argv[1], autocommit=True)
db.execute("set timezone = 'UTC'")
db.execute((here / "tables.sql").read_text())
db.execute((here / "rows.sql").read_text())
out = ["PostgreSQL %s. Written by answers.py." % db.info.parameter_status("server_version")]
for query in (here / "queries.sql").read_text().splitlines():
    out.append("> " + query)
    result = db.pgconn.exec_(query.encode())
    if error := result.error_field(psycopg.pq.DiagnosticField.SQLSTATE):
        out.append("! " + error.decode())
        continue
    columns = range(result.nfields)
    out.append(": " + "\t".join(result.fname(at).decode() for at in columns))
    for row in range(result.ntuples):
        values = (result.get_value(row, at) for at in columns)
        out.append("= " + "\t".join("\\N" if value is None else value.decode() for value in values))
(here / "answers.txt").write_text("\n".join(out) + "\n")
