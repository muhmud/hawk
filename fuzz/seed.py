"""Seeds the fuzz corpora with files hawk reads and writes, so that fuzzing starts from
inputs that get past magic numbers and checksums. Run from fuzz/ with a built hawk:

    python3 seed.py ../target/release/hawk

The first byte of a `formats` or `files` input chooses the format, as the target's
`FORMATS` orders them. A `store` input is chunks, as `fuzz_targets/store.rs` reads them.
"""

import os
import shutil
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time

HAWK = os.path.abspath(sys.argv[1])
FORMATS = ["csv", "tsv", "json", "yaml", "toml", "xml", "logfmt", "env", "properties", "text"]
DOCUMENTS = {
    "csv": 'id,name,amount\n1,ann,2.50\n2,"b, o",-0.1\n',
    "tsv": "id\tname\n1\tann\n2\tbo\n",
    "json": '[{"id": 1, "tags": ["a", "b"], "o": {"x": 1.5}}, {"id": 2, "n": null}]',
    "yaml": "- id: 1\n  tags: [a, b]\n  o: {x: 1.5}\n- &r\n  id: 2\n- *r\n",
    "toml": '[[rows]]\nid = 1\nname = "ann"\n[[rows]]\nid = 2\nwhen = 2024-03-01\n',
    "xml": '<?xml version="1.0"?><rows><row id="1"><name>ann</name></row><row id="2"/></rows>',
    "logfmt": 'level=info msg="hello world" n=3\nlevel=warn msg=x\n',
    "env": 'NAME=ann\nexport PATH="/bin"\n# comment\n',
    "properties": "name=ann\nkey\\ two = value \\\n  more\n",
    "text": "a b c\n1 2 3\n",
}


def write(directory, name, data):
    os.makedirs(directory, exist_ok=True)
    with open(os.path.join(directory, name), "wb") as out:
        out.write(data)


def hawk(*args, check=True):
    return subprocess.run([HAWK, *args], check=check, capture_output=True)


def frames(data):
    """The payloads of the frames end to end in `data`, as `log::frame()` writes them."""
    payloads, at = [], 0
    while at + 8 <= len(data):
        (length,) = struct.unpack_from("<I", data, at)
        if length == 0 or at + 8 + length > len(data):
            break
        payloads.append(data[at + 8 : at + 8 + length])
        at += 8 + length
    return payloads


def chunk(kind, payload):
    return bytes([kind]) + struct.pack("<H", len(payload)) + payload


def store_input(directory):
    """A `store` input of the store in `directory`, with the last segment of its log."""
    parts = []
    for kind, name in [(0, "manifest"), (2, "data.0")]:
        path = os.path.join(directory, name)
        if os.path.exists(path):
            parts += [chunk(kind, payload) for payload in frames(open(path, "rb").read())]
    log = os.path.join(directory, "log")
    segments = sorted(name for name in os.listdir(log) if name.endswith(".log")) if os.path.isdir(log) else []
    if segments:
        parts.append(chunk(3, struct.pack("<Q", int(segments[-1][: -len(".log")]))))
        parts += [chunk(1, payload) for payload in frames(open(os.path.join(log, segments[-1]), "rb").read())]
    return b"".join(parts)


def seed_stores(work):
    declare = 'local t = store("%s"):table("t", schema({ id = types.integer, v = types.text }, { key = "id" }))\n'
    inserts = "".join('t:insert { id = %d, v = "%s" }\n' % (n, "v" * n) for n in range(1, 30))
    for name, program, crash in [
        ("checkpointed", inserts, False),
        ("logged", inserts + "while true do end\n", True),
        ("both", inserts + 'store("%s"):checkpoint()\n' + 't:delete { id = 3 }\nt:insert { id = 99, v = "late" }\nwhile true do end\n', True),
    ]:
        directory = os.path.join(work, name)
        script = os.path.join(work, name + ".lua")
        with open(script, "w") as out:
            out.write((declare % directory) + program.replace("%s", directory))
        process = subprocess.Popen([HAWK, "-f", script], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if crash:
            time.sleep(1)
            process.send_signal(signal.SIGKILL)
        process.wait()
        write("corpus/store", name, store_input(directory))


def seed_files(work):
    csv = os.path.join(work, "t.csv")
    with open(csv, "w") as out:
        out.write("id,name,amount,when\n1,ann,2.50,2024-03-01\n2,bo,-0.10,2024-03-02\n")
    json = os.path.join(work, "t.json")
    with open(json, "w") as out:
        out.write('[{"id": 1, "o": {"x": [1, 2]}, "d": 1234567890123456789012.5}, {"id": 2, "o": null}]')
    for name, source in [("plain", csv), ("nested", json)]:
        parquet = os.path.join(work, name + ".parquet")
        hawk('write("%s")' % parquet, source)
        write("corpus/files", "parquet-" + name, b"\x00" + open(parquet, "rb").read())
    book = os.path.join("..", "tests", "data", "book.xlsx")
    write("corpus/files", "xlsx", b"\x01" + open(book, "rb").read())
    database = os.path.join(work, "t.db")
    connection = sqlite3.connect(database)
    connection.execute("create table t (id integer primary key, name text, amount real)")
    connection.executemany("insert into t values (?, ?, ?)", [(1, "ann", 2.5), (2, "bo", None)])
    connection.commit()
    connection.close()
    write("corpus/files", "sqlite", b"\x02" + open(database, "rb").read())


def seed_formats():
    for at, name in enumerate(FORMATS):
        write("corpus/formats", name, bytes([at]) + DOCUMENTS[name].encode())


def main():
    work = tempfile.mkdtemp(prefix="hawk-seed-")
    try:
        seed_formats()
        seed_files(work)
        seed_stores(work)
    finally:
        shutil.rmtree(work)


main()
