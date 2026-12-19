"""Writes the schemas of TPC-H for each server from DuckDB's columns."""
import csv, collections, sys
keys={'region':['r_regionkey'],'nation':['n_nationkey'],'supplier':['s_suppkey'],'customer':['c_custkey'],'part':['p_partkey'],'partsupp':['ps_partkey','ps_suppkey'],'orders':['o_orderkey'],'lineitem':['l_orderkey','l_linenumber']}
index={'nation':['n_regionkey'],'supplier':['s_nationkey'],'customer':['c_nationkey'],'partsupp':['ps_suppkey'],'orders':['o_custkey','o_orderdate'],'lineitem':['l_partkey','l_suppkey','l_shipdate']}
order={'lineitem':'l_shipdate','orders':'o_orderdate'}
t=collections.OrderedDict()
for r in csv.DictReader(open('tpch/columns.csv')): t.setdefault(r['table_name'],[]).append((r['column_name'],r['data_type']))
h=lambda d:'types.integer' if d in('BIGINT','INTEGER') else 'types.date' if d=='DATE' else 'types.decimal { places = 2 }' if d.startswith('DEC') else 'types.text'
out=['-- TPC-H in tables of columns, held in memory, or in the store STORE if that is given. Tables','-- that have rows already are not loaded.','--','--   LOAD=DIRECTORY [STORE=DIRECTORY] hawk -f tpch.lua','--','-- The directory has Parquet files of 500,000 rows, e.g. orders_2.parquet. Written by `mk.py`.','local shop = store(env.STORE)','local tables = {}']
for n,c in t.items():
    out.append(f'tables.{n} = shop:table("{n}", schema({{ '+', '.join(f'{a} = {h(d)}' for a,d in c)+f' }}), {{ engine = "columns", order = "{order.get(n,keys[n][0])}" }})')
out.append('''-- How many files a table has, if more than one. They are in the table's order.
for name, files in pairs { lineitem = 13, orders = 3, partsupp = 2 } do tables[name .. ""] = { tables[name], files } end
for name, table in pairs(tables) do
  local files = 1
  if type(table) == "table" then table, files = table[1], table[2] end
  for part = 0, #table == 0 and files - 1 or -1 do table:append(source(env.LOAD .. "/" .. name .. "_" .. part .. ".parquet")) end
end
serve("postgres://127.0.0.1:17433"):store("tpch", shop, { timeout = "10m", memory = "2GB" })
serve("hawk://127.0.0.1:17071"):store("tpch", shop, { timeout = "10m", memory = "2GB" })''')
open(sys.argv[1]+'/tpch.lua','w').write('\n'.join(out)+'\n')
g=lambda d:{'BIGINT':'bigint','INTEGER':'integer','DATE':'date'}.get(d, d.lower().replace('decimal','numeric') if d.startswith('DEC') else 'TEXT')
def ddl(text,quote=''): 
    s=[]
    for n,c in t.items(): s.append(f'create table {n} ('+', '.join(f'{a} {g(d).replace("TEXT",text)} not null' for a,d in c)+');')
    return s
pg=ddl('text')+[f"copy {n} from '{sys.argv[2]}/tpch/{n}.csv' csv;" for n in t]+[f'alter table {n} add primary key ({", ".join(k)});' for n,k in keys.items()]+[f'create index on {n} ({c});' for n,k in index.items() for c in k]+['vacuum analyze;']
open('pg.sql','w').write('\n'.join(pg)+'\n')
my=[]
for n,c in t.items(): my.append(f'create table {n} ('+', '.join(f'{a} {g(d).replace("TEXT","varchar(200)")} not null' for a,d in c)+f', primary key ({", ".join(keys[n])})) character set latin1;')
my+=[f"load data infile '{sys.argv[2]}/tpch/{n}.csv' into table {n} fields terminated by ',' optionally enclosed by '\"';" for n in t]
my+=[f'alter table {n} '+', '.join(f'add index ({c})' for c in k)+';' for n,k in index.items()]+['analyze table '+', '.join(t)+';']
open('my.sql','w').write('\n'.join(my)+'\n')
ch=[]
for n,c in t.items(): ch.append(f'create table {n} ('+', '.join(f'{a} '+{'BIGINT':'Int64','INTEGER':'Int32','DATE':'Date'}.get(d,d.capitalize().replace('Decimal','Decimal') if d.startswith('DEC') else 'String') for a,d in c)+f') engine = MergeTree order by ({", ".join(([order[n]] if n in order else [])+keys[n])});')
ch+=[f"insert into {n} from infile '{sys.argv[2]}/tpch/{n}.parquet' format Parquet;" for n in t]
open('ch.sql','w').write('\n'.join(ch)+'\n')
