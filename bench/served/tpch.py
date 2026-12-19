"""tpch.py SYSTEM ROUNDS [QUERIES]: runs TPC-H's queries, prints the best time of each in ms, and
writes the answers to SYSTEM.answers."""
import sys, time, json, re, decimal, datetime, os
system, rounds = sys.argv[1], int(sys.argv[2]); here=os.path.dirname(os.path.abspath(__file__))
which=[int(q) for q in sys.argv[3].split(',')] if len(sys.argv)>3 else range(1,23)
def plain(v):
    if isinstance(v,(int,float,decimal.Decimal)): return round(float(v),4)
    if isinstance(v,(datetime.date,)): return str(v)[:10]
    if isinstance(v,(bytes,bytearray)): return v.decode()
    if isinstance(v,str):
        try: return round(float(v),4) if re.fullmatch(r'-?\d+(\.\d+)?',v) else v.rstrip()
        except ValueError: return v
    return v
if system in('hawk','postgres'):
    import psycopg
    c=psycopg.connect('host=127.0.0.1 port=%d dbname=tpch user=bench password=x'%(17433 if system=='hawk' else 15433),autocommit=True,cursor_factory=psycopg.ClientCursor)
    def run(q): return c.execute(q).fetchall()
elif system=='mysql':
    import pymysql
    c=pymysql.connect(host='127.0.0.1',port=13307,user='bench',password='bench',database='tpch',read_timeout=120)
    def run(q):
        with c.cursor() as k: k.execute(q); return k.fetchall()
elif system=='duckdb':
    import duckdb
    c=duckdb.connect(here+'/tpch.duckdb',read_only=True)
    def run(q): return c.execute(q).fetchall()
elif system=='clickhouse':
    import urllib.request
    def run(q): 
        r=urllib.request.Request('http://127.0.0.1:18123/?database=default&default_format=JSONCompactEachRow&output_format_json_quote_decimals=1&join_use_nulls=1',data=q.encode())
        return [json.loads(l) for l in urllib.request.urlopen(r,timeout=120).read().splitlines()]
ans={}; times={}
for n in which:
    q=open(f'{here}/q/{n}.sql').read().strip().rstrip(';')
    best=None
    for _ in range(rounds):
        t=time.perf_counter()
        try: rows=run(q)
        except Exception as e:
            best=None; ans[n]=f'{type(e).__name__} {str(e)[:300]}'; 
            if system=='mysql':
                import pymysql; c=pymysql.connect(host='127.0.0.1',port=13307,user='bench',password='bench',database='tpch',read_timeout=120)
            break
        d=(time.perf_counter()-t)*1000; best=d if best is None else min(best,d); ans[n]=[[plain(v) for v in r] for r in rows]
    times[n]=best; print(n, 'failed '+ans[n] if best is None else f'{best:.1f}', flush=True)
json.dump(ans,open(f'{here}/{system}.answers','w')); json.dump(times,open(f'{here}/{system}.times','w'))
