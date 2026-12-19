"""TPC-H's queries 1, 3 and 6 as programs over hawk's own protocol: the best time of each in ms."""
import subprocess, time, json, sys
H=sys.argv[1]; C='local shop = connect("hawk://127.0.0.1:17071/tpch", { timeout = "5m" })\n'
Q={'connect only':'','1':'''shop:run(function()
  return lineitem:rows():where(|l_shipdate <= date("1998-09-02")|)
    :select { "l_returnflag", "l_linestatus", a = sum("l_quantity"), b = sum("l_extendedprice"),
      c = sum(|l_extendedprice * (1 - l_discount)|), d = sum(|l_extendedprice * (1 - l_discount) * (1 + l_tax)|),
      e = avg("l_quantity"), f = avg("l_extendedprice"), g = avg("l_discount"), n = count() }
    :sort { "l_returnflag", "l_linestatus" }
end):write()''','3':'''shop:run(function()
  return customer:rows():where(|c_mktsegment == "BUILDING"|)
    :join(orders:rows():where(|o_orderdate < date("1995-03-15")|), { left = "c_custkey", right = "o_custkey" })
    :join(lineitem:rows():where(|l_shipdate > date("1995-03-15")|), { left = "o_orderkey", right = "l_orderkey" })
    :select { "o_orderkey", "o_orderdate", "o_shippriority", revenue = sum(|l_extendedprice * (1 - l_discount)|) }
    :sort { desc "revenue", "o_orderdate" }:head(10)
end):write()''','6':'''shop:run(function()
  return lineitem:rows():where(|l_shipdate >= date("1994-01-01") and l_shipdate < date("1995-01-01")
    and l_discount >= 0.05 and l_discount <= 0.07 and l_quantity < 24|):select { revenue = sum(|l_extendedprice * l_discount|) }
end):write()'''}
for n,p in Q.items():
    best=9e9
    for _ in range(3):
        t=time.perf_counter(); r=subprocess.run([H,C+p],stdin=subprocess.DEVNULL,capture_output=True,text=True); best=min(best,(time.perf_counter()-t)*1000)
    print(n,f'{best:.1f}',r.stdout[:400] if r.returncode==0 else r.stderr[:300],flush=True)
