-- TPC-H in tables of columns, held in memory, or in the store STORE if that is given. Tables
-- that have rows already are not loaded.
--
--   LOAD=DIRECTORY [STORE=DIRECTORY] hawk -f tpch.lua
--
-- The directory has Parquet files of 500,000 rows, e.g. orders_2.parquet. Written by `mk.py`.
local shop = store(env.STORE)
local tables = {}
tables.customer = shop:table("customer", schema({ c_custkey = types.integer, c_name = types.text, c_address = types.text, c_nationkey = types.integer, c_phone = types.text, c_acctbal = types.decimal { places = 2 }, c_mktsegment = types.text, c_comment = types.text }), { engine = "columns", order = "c_custkey" })
tables.lineitem = shop:table("lineitem", schema({ l_orderkey = types.integer, l_partkey = types.integer, l_suppkey = types.integer, l_linenumber = types.integer, l_quantity = types.decimal { places = 2 }, l_extendedprice = types.decimal { places = 2 }, l_discount = types.decimal { places = 2 }, l_tax = types.decimal { places = 2 }, l_returnflag = types.text, l_linestatus = types.text, l_shipdate = types.date, l_commitdate = types.date, l_receiptdate = types.date, l_shipinstruct = types.text, l_shipmode = types.text, l_comment = types.text }), { engine = "columns", order = "l_shipdate" })
tables.nation = shop:table("nation", schema({ n_nationkey = types.integer, n_name = types.text, n_regionkey = types.integer, n_comment = types.text }), { engine = "columns", order = "n_nationkey" })
tables.orders = shop:table("orders", schema({ o_orderkey = types.integer, o_custkey = types.integer, o_orderstatus = types.text, o_totalprice = types.decimal { places = 2 }, o_orderdate = types.date, o_orderpriority = types.text, o_clerk = types.text, o_shippriority = types.integer, o_comment = types.text }), { engine = "columns", order = "o_orderdate" })
tables.part = shop:table("part", schema({ p_partkey = types.integer, p_name = types.text, p_mfgr = types.text, p_brand = types.text, p_type = types.text, p_size = types.integer, p_container = types.text, p_retailprice = types.decimal { places = 2 }, p_comment = types.text }), { engine = "columns", order = "p_partkey" })
tables.partsupp = shop:table("partsupp", schema({ ps_partkey = types.integer, ps_suppkey = types.integer, ps_availqty = types.integer, ps_supplycost = types.decimal { places = 2 }, ps_comment = types.text }), { engine = "columns", order = "ps_partkey" })
tables.region = shop:table("region", schema({ r_regionkey = types.integer, r_name = types.text, r_comment = types.text }), { engine = "columns", order = "r_regionkey" })
tables.supplier = shop:table("supplier", schema({ s_suppkey = types.integer, s_name = types.text, s_address = types.text, s_nationkey = types.integer, s_phone = types.text, s_acctbal = types.decimal { places = 2 }, s_comment = types.text }), { engine = "columns", order = "s_suppkey" })
-- How many files a table has, if more than one. They are in the table's order.
for name, files in pairs { lineitem = 13, orders = 3, partsupp = 2 } do tables[name .. ""] = { tables[name], files } end
for name, table in pairs(tables) do
  local files = 1
  if type(table) == "table" then table, files = table[1], table[2] end
  for part = 0, #table == 0 and files - 1 or -1 do table:append(source(env.LOAD .. "/" .. name .. "_" .. part .. ".parquet")) end
end
serve("postgres://127.0.0.1:17433"):store("tpch", shop, { timeout = "10m", memory = "2GB" })
serve("hawk://127.0.0.1:17071"):store("tpch", shop, { timeout = "10m", memory = "2GB" })
