-- The server of hawk's side of `bench/served`: sysbench's table, over both protocols.
--
--   DATA=DIRECTORY [ROWS=rows.csv] hawk -f oltp.lua
--
-- With ROWS it loads the table from that and ends.
local directory, rows = env.DATA, env.ROWS
local shop = store(directory, { sync = "commit" })
local sbtest1 = shop:table("sbtest1", schema({
  id = types.integer, k = types.integer, c = types.text, pad = types.text,
}, { key = "id", index = { "k" } }))
if rows then
  sbtest1:insert(source(rows))
else
  serve("hawk://127.0.0.1:17070"):store("bench", shop)
  serve("postgres://127.0.0.1:17432"):store("bench", shop)
end
