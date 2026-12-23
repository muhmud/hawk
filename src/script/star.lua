-- star(): a star schema kept from the tables of a store by a follower; see
-- `script::star`, whose glossary this file shares.
--
-- plan    what `script::star::plan()` checked and declared: the fact and dimensions,
--         each a part with its `source` table, its `target` table in olap, the
--         `select` that makes a target row from a source row, and the source's `fields`
-- net     the last change a commit makes to each key of a source: the row it leaves,
--         or false for none

local plan_of = ...

-- The text that tells the key `key`, a table of the key's fields, from others.
local function identity(key, fields)
  local parts = {}
  for at, field in ipairs(fields) do
    parts[at] = tostring(key[field])
  end
  return table.concat(parts, "\0")
end

-- The key of the target's row for `key`, as `delete()` takes it.
local function deleted_key(key, fields)
  if #fields == 1 then
    return key[fields[1]]
  end
  return key
end

-- Removes every row of the fact, by key, so that readers of olap's log see each go.
local function clear_fact(part)
  local keys = {}
  part.target:rows():each(function(row)
    local key = {}
    for _, field in ipairs(part.key) do
      key[field] = row[field]
    end
    keys[#keys + 1] = deleted_key(key, part.key)
  end)
  if #keys > 0 then
    part.target:delete(keys)
  end
end

-- Applies what `tx` does to the source of `part` to its target. A migration or drop of
-- the source empties the target first, and the rows that follow a migration fill it.
local function apply(tx, part, fact)
  local key = part.key
  if type(key) == "string" then
    key = { key }
  end
  local net, order, cleared = {}, {}, false
  for change in tx:changes { table = part.source } do
    local op = change.op
    if op == "migrate" or op == "drop" then
      net, order, cleared = {}, {}, true
    elseif op == "insert" or op == "update" or op == "delete" then
      local id = identity(change.key, key)
      if net[id] == nil then
        order[#order + 1] = id
      end
      net[id] = { key = change.key, row = op ~= "delete" and change.after }
    end
  end
  if cleared then
    if fact then
      clear_fact(part)
    else
      part.target:delete(function() return true end)
    end
  end
  local keys, rows = {}, {}
  for _, id in ipairs(order) do
    local entry = net[id]
    if entry.row then
      local row = entry.row
      for _, field in ipairs(part.fields) do
        if row[field] == nil then
          row[field] = null
        end
      end
      rows[#rows + 1] = row
    else
      keys[#keys + 1] = deleted_key(entry.key, key)
    end
  end
  if #keys > 0 then
    if fact then
      part.target:delete(keys)
    else
      for _, one in ipairs(keys) do
        part.target:delete(one)
      end
    end
  end
  if #rows > 0 then
    part.target:upsert(from(rows):select(part.select))
  end
end

local Star = {}
Star.__index = Star

-- `sales:rows()`: the fact with the columns of each dimension, named `DIMENSION_COLUMN`,
-- as a stream. A fact whose dimension lacks its row has nulls for that dimension's
-- columns.
function Star:rows()
  local plan = self.plan
  local rows = plan.fact.target:rows()
  for _, part in ipairs(plan.dimensions) do
    local renamed = { [part.name] = part.key }
    for _, column in ipairs(part.columns) do
      renamed[part.name .. "_" .. column] = column
    end
    rows = rows:join(part.target:rows():select(renamed), { part.name, kind = "left" })
  end
  return rows
end

function star(olap, spec)
  local plan = plan_of(olap, spec)
  local tables = { plan.fact.source }
  for _, part in ipairs(plan.dimensions) do
    if part.source then
      tables[#tables + 1] = part.source
    end
  end
  plan.from:reader(plan.reader):follow(function(tx)
    apply(tx, plan.fact, true)
    for _, part in ipairs(plan.dimensions) do
      if part.source then
        apply(tx, part, false)
      end
    end
  end, { into = plan.into, tables = tables })
  local dimensions = {}
  for _, part in ipairs(plan.dimensions) do
    dimensions[part.name] = part.target
  end
  return setmetatable({ plan = plan, name = plan.name, facts = plan.fact.target, dimensions = dimensions }, Star)
end
