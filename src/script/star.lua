-- star(): a star schema kept from the tables of a store by a follower; see
-- `script::star`, whose glossary this file shares.
--
-- plan    what `script::star::plan()` checked and declared: the fact and dimensions,
--         each a part with its `source` table, its `target` table in olap, the
--         `select` that makes a target row from a source row, and the source's `fields`
-- net     the last change a commit makes to each key of a source: the row it leaves,
--         or false for none

local plan_of = ...

-- The text of `value` that tells it from other values, null included.
local function text(value)
  if value == nil or value == null then
    return "\0"
  end
  return tostring(value)
end

-- The text that tells the key `key`, a table of the key's fields, from others.
local function identity(key, fields)
  local parts = {}
  for at, field in ipairs(fields) do
    parts[at] = text(key[field])
  end
  return table.concat(parts, "\0")
end

-- The key of a row for `key`, as `delete()` takes it.
local function deleted_key(key, fields)
  if #fields == 1 then
    return key[fields[1]]
  end
  return key
end

-- Removes every row of the column table `target`, whose key is `fields`, by key, so
-- that readers of olap's log see each go.
local function clear_columns(target, fields)
  local keys = {}
  target:rows():each(function(row)
    local key = {}
    for _, field in ipairs(fields) do
      key[field] = row[field]
    end
    keys[#keys + 1] = deleted_key(key, fields)
  end)
  if #keys > 0 then
    target:delete(keys)
  end
end

-- The net of what `tx` does to the source of `part`: the entry of each key, the keys in
-- the order first changed, and whether a migration or drop emptied the source. Only
-- the changes after the last of those count, so after a migration the entries are the
-- rows it logged as inserts.
local function netted(tx, part, key)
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
      local row = op ~= "delete" and change.after
      if row then
        for _, field in ipairs(part.fields) do
          if row[field] == nil then
            row[field] = null
          end
        end
      end
      net[id] = { key = change.key, row = row }
    end
  end
  return net, order, cleared
end

-- Applies what `tx` does to the source of `part`, the fact or a dimension without
-- history, to its target.
local function apply(tx, part, fact)
  local key = part.key
  if type(key) == "string" then
    key = { key }
  end
  local net, order, cleared = netted(tx, part, key)
  if cleared then
    if fact then
      clear_columns(part.target, key)
    else
      part.target:delete(function() return true end)
    end
  end
  local keys, rows = {}, {}
  for _, id in ipairs(order) do
    local entry = net[id]
    if entry.row then
      rows[#rows + 1] = entry.row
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

-- Whether `a` and `b` have the same values of `columns`.
local function same(a, b, columns)
  for _, column in ipairs(columns) do
    if text(a[column]) ~= text(b[column]) then
      return false
    end
  end
  return true
end

-- The row of a version of the key `key` of `part`, with `fields` and the chosen columns
-- of `row`.
local function version_row(part, key, fields, row)
  local version = { [part.key] = key }
  for name, value in pairs(fields) do
    version[name] = value
  end
  for _, column in ipairs(part.columns) do
    local value = row[column]
    if value == nil then
      value = null
    end
    version[column] = value
  end
  return version
end

-- Applies what `tx` does to the source of `part`, a dimension with history, to its
-- versions and its current table; see `history` in the glossary.
local function apply_history(tx, part)
  local net, order, cleared = netted(tx, part, { part.key })
  if cleared then
    clear_columns(part.target, { part.key, "version" })
    part.current:delete(function() return true end)
  end
  local versions = {}
  for _, id in ipairs(order) do
    local entry = net[id]
    local key = entry.key[part.key]
    local current = part.current:get(key)
    local live = current ~= nil and not current.deleted
    if not (entry.row and live and same(current, entry.row, part.columns)) then
      if live then
        local fields = { version = current.version, valid_from = current.valid_from or null, valid_to = tx.at }
        versions[#versions + 1] = version_row(part, key, fields, current)
      end
      if entry.row then
        local fields = { version = current and current.version + 1 or 1, valid_from = current and tx.at or null }
        local now = version_row(part, key, fields, entry.row)
        now.valid_to = null
        versions[#versions + 1] = now
        fields.deleted = false
        part.current:upsert(version_row(part, key, fields, entry.row))
      elseif live then
        part.current:update { [part.key] = key, deleted = true }
      end
    end
  end
  if #versions > 0 then
    part.target:upsert(versions)
  end
end

-- A function of a fact row that gives the version of the dimension `part`, which has
-- history, valid at the row's time. It reads every version the first time it is
-- called.
local function version_at(part)
  local by
  return function(row)
    if by == nil then
      by = {}
      part.target:rows():each(function(row)
        local version = { valid_from = row.valid_from, valid_to = row.valid_to }
        for _, column in ipairs(part.columns) do
          version[column] = row[column]
        end
        local id = text(row[part.key])
        local list = by[id] or {}
        list[#list + 1] = version
        by[id] = list
      end)
    end
    local at = row[part.time]
    for _, version in ipairs(by[text(row[part.name])] or {}) do
      local from, to = version.valid_from, version.valid_to
      local started = from == nil or from == null or (at ~= nil and at ~= null and from <= at)
      local ended = to ~= nil and to ~= null and (at == nil or at == null or at >= to)
      if started and not ended then
        return version
      end
    end
  end
end

local Star = {}
Star.__index = Star

-- The fact with the columns of the dimensions of `plan` that `wanted` names, or of
-- every one if it is nil, as a stream; see `Star:rows()`.
local function joined(plan, wanted)
  local rows = plan.fact.target:rows()
  for _, part in ipairs(plan.dimensions) do
    if wanted == nil or wanted[part.name] then
      if part.current then
        local find, columns = version_at(part), {}
        for _, column in ipairs(part.columns) do
          columns[part.name .. "_" .. column] = function(row)
            local version = find(row)
            return version and version[column]
          end
        end
        rows = rows:update(columns)
      else
        local renamed = { [part.name] = part.key }
        for _, column in ipairs(part.columns) do
          renamed[part.name .. "_" .. column] = column
        end
        rows = rows:join(part.target:rows():select(renamed), { part.name, kind = "left" })
      end
    end
  end
  return rows
end

-- `sales:rows(dimensions)`: the fact with the columns of each dimension, named
-- `DIMENSION_COLUMN`, as a stream. A list of names in `dimensions` keeps to those. A fact
-- whose dimension lacks its row has nulls for that dimension's columns, and a dimension
-- with history gives the version valid at the fact's time.
function Star:rows(dimensions)
  local plan, wanted = self.plan, nil
  if dimensions ~= nil then
    if type(dimensions) ~= "table" then
      error(plan.name .. ": rows takes a list of dimensions, e.g. { \"customer\" }", 0)
    end
    wanted = {}
    for _, name in ipairs(dimensions) do
      local found = false
      for _, part in ipairs(plan.dimensions) do
        found = found or part.name == name
      end
      if not found then
        error(plan.name .. ": rows: no dimension is called " .. tostring(name), 0)
      end
      wanted[name] = true
    end
  end
  return joined(plan, wanted)
end

-- The column of `Star:rows()` that the level `name` is, e.g. "customer.city" is
-- `customer_city`, and the dimension's name. A dimension's name alone, or with its
-- key, is the fact's key.
local function level_of(plan, name)
  local dimension, column = string.match(name, "^([^.]+)%.(.+)$")
  dimension = dimension or name
  for _, part in ipairs(plan.dimensions) do
    if part.name == dimension then
      if column == nil or column == part.key then
        return dimension, dimension
      end
      for _, known in ipairs(part.columns) do
        if known == column then
          return dimension .. "_" .. column, dimension
        end
      end
      error(plan.name .. ": query: the dimension " .. dimension .. " has no column called " .. column, 0)
    end
  end
  error(plan.name .. ": query: no dimension is called " .. dimension, 0)
end

local function list(value, option, plan)
  if value == nil then
    return {}
  end
  if type(value) ~= "table" then
    error(plan.name .. ": query: " .. option .. " is a list of names", 0)
  end
  return value
end

-- `sales:query { rows = { level, ... }, columns = { level, ... }, measures = { name, ... },
-- where = { [level] = value or { value, ... } } }`: the measures of the facts that
-- `where` passes, for each tuple of the levels of `rows` and then `columns`, in their
-- order, as a stream with a column for each level, by its name, and each measure. A
-- fact whose dimension lacks its row is under the level's null member, the unknown one.
function Star:query(spec)
  local plan = self.plan
  if type(spec) ~= "table" then
    error(plan.name .. ": query takes a table of rows, columns, measures and where", 0)
  end
  for option in pairs(spec) do
    if option ~= "rows" and option ~= "columns" and option ~= "measures" and option ~= "where" then
      error(plan.name .. ': query: no option is called "' .. tostring(option) .. '"; there are rows, columns, measures and where', 0)
    end
  end
  local wanted, select, order, filters = {}, {}, {}, {}
  for _, option in ipairs { "rows", "columns" } do
    for _, name in ipairs(list(spec[option], option, plan)) do
      local column, dimension = level_of(plan, name)
      wanted[dimension] = true
      if select[name] == nil then
        select[name] = column
        order[#order + 1] = name
      end
    end
  end
  for name, value in pairs(spec.where or {}) do
    local column, dimension = level_of(plan, name)
    wanted[dimension] = true
    local values = value
    if type(value) ~= "table" then
      values = { value }
    end
    filters[#filters + 1] = { column = column, values = values }
  end
  local measures = list(spec.measures, "measures", plan)
  if #measures == 0 then
    error(plan.name .. ": query: name a measure, e.g. measures = { \"qty\" }", 0)
  end
  for _, name in ipairs(measures) do
    local kind = plan.measures[name]
    if kind == nil then
      error(plan.name .. ": query: no measure is called " .. tostring(name), 0)
    end
    if plan.fact.select[name] == nil then
      select[name] = _ENV[kind]()
    else
      select[name] = _ENV[kind](name)
    end
  end
  local rows = joined(plan, wanted)
  if #filters > 0 then
    rows = rows:where(function(row)
      for _, filter in ipairs(filters) do
        local value, found = row[filter.column], false
        for _, wanted_value in ipairs(filter.values) do
          if value == wanted_value then
            found = true
            break
          end
        end
        if not found then
          return false
        end
      end
      return true
    end)
  end
  rows = rows:select(select)
  if #order > 0 then
    rows = rows:sort(order)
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
      if part.current then
        apply_history(tx, part)
      elseif part.source then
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
