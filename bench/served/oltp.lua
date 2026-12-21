-- hawk::oltp
-- The server of hawk's side of `bench/served`: sysbench's table, over both protocols.
--
--   DATA=DIRECTORY [ROWS=rows.csv] [WORKERS=4] [PARTS=1] [CHECKPOINT=8GB] hawk -f oltp.lua
--
-- With ROWS it loads the table from that and ends. WORKERS is how many Luas answer, and
-- PARTS divides the table into partitions by `id`, so that they write it at once. CHECKPOINT is
-- how much log begins a checkpoint.
local directory, rows = env.DATA, env.ROWS
local copies = tonumber(env.WORKERS or "1")
if copies > 1 then
  workers(copies)
end
local shop = store(directory, { sync = env.SYNC or "commit", checkpoint = env.CHECKPOINT })
local sbtest1 = shop:table("sbtest1", schema({
  id = types.integer, k = types.integer, c = types.text, pad = types.text,
}, { key = "id", index = { "k" } }), env.PARTS and { partition = "id" } or nil)
if rows then
  sbtest1:insert(source(rows))
else
  serve("hawk://127.0.0.1:17070"):store("bench", shop)
  serve("postgres://127.0.0.1:17432"):store("bench", shop)
end
