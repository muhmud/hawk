-- Functions for nested values: objects and arrays as a program sees them.
--
-- object  a table with named keys, e.g. { name = "ann" }
-- array   a table marked by array(), or one with items at 1..n
-- path    where a value is inside another, as text: "customer.tags[2]"
-- steps   a path as a list of keys and 1-based positions, where a negative position
--         counts from the end: { "customer", "tags", 2 }

local steps_of = ...
local ARRAY = getmetatable(array())

local function is_array(value)
  return type(value) == "table" and (getmetatable(value) == ARRAY or #value > 0)
end

local function is_object(value)
  return type(value) == "table" and not is_array(value)
end

-- The key that `step` stands for in `value`.
local function key_of(value, step)
  if type(step) == "number" and step < 0 then
    return #value + 1 + step
  end
  return step
end

local function steps(path)
  if type(path) == "table" then
    return path
  end
  return steps_of(tostring(path))
end

function get(value, path)
  for _, step in ipairs(steps(path)) do
    local kind = type(value)
    if kind ~= "table" and kind ~= "userdata" then
      return nil
    end
    value = value[key_of(value, step)]
  end
  return value
end

-- Sets the value at `path` and returns `value`. A missing object or array on the way
-- is made, according to whether the step after it is a key or a position.
function set(value, path, new)
  local route = steps(path)
  local at = value
  for index = 1, #route - 1 do
    local key = key_of(at, route[index])
    if type(at[key]) ~= "table" then
      at[key] = type(route[index + 1]) == "number" and array() or {}
    end
    at = at[key]
  end
  if #route > 0 then
    at[key_of(at, route[#route])] = new
  end
  return value
end

-- Removes the value at `path` and returns `value`. Items after one removed from an
-- array move down.
function del(value, path)
  local route = steps(path)
  local at = value
  for index = 1, #route - 1 do
    at = type(at) == "table" and at[key_of(at, route[index])] or nil
  end
  if type(at) == "table" and #route > 0 then
    local key = key_of(at, route[#route])
    if is_array(at) and type(key) == "number" then
      if key >= 1 and key <= #at then
        table.remove(at, key)
      end
    else
      at[key] = nil
    end
  end
  return value
end

-- A copy of `value` in which `change` has been applied to every value inside it and
-- then to the whole, innermost first.
function walk(value, change)
  if type(value) == "table" then
    local copy = is_array(value) and array() or {}
    for key, inner in pairs(value) do
      copy[key] = walk(inner, change)
    end
    value = copy
  end
  return change(value)
end

local function quoted(key)
  if type(key) == "string" and key:match("^[%a_][%w_]*$") then
    return key
  end
  return '["' .. tostring(key) .. '"]'
end

-- The path of every value inside `value`, outermost first, e.g.
-- { "a", "a.b", "a.b[1]" }.
function paths(value)
  local found = array()
  local function visit(inner, prefix)
    if type(inner) ~= "table" then
      return
    end
    local listed = is_array(inner)
    for key, item in pairs(inner) do
      local path
      if listed then
        path = prefix .. "[" .. key .. "]"
      elseif prefix == "" or quoted(key):sub(1, 1) == "[" then
        path = prefix .. quoted(key)
      else
        path = prefix .. "." .. key
      end
      found[#found + 1] = path
      visit(item, path)
    end
  end
  visit(value, "")
  return found
end

function keys(value)
  local found = array()
  for key in pairs(value) do
    found[#found + 1] = key
  end
  return found
end

function values(value)
  local found = array()
  for _, item in pairs(value) do
    found[#found + 1] = item
  end
  return found
end

-- An array of { key = k, value = v } for each entry of `value`.
function entries(value)
  local found = array()
  for key, item in pairs(value) do
    found[#found + 1] = { key = key, value = item }
  end
  return found
end

-- `object(list)` is the object that `entries()` would give `list` for. `object`
-- also holds the functions of objects, such as `object.merge()`.
object = setmetatable({}, {
  __call = function(_, list)
    local made = {}
    for _, entry in ipairs(list) do
      made[entry.key] = entry.value
    end
    return made
  end,
})

-- A new value holding the entries of each argument, where a later one wins. Objects
-- under the same key are merged in the same way, and anything else is replaced.
function object.merge(...)
  local merged = {}
  local given = table.pack(...)
  for index = 1, given.n do
    local from = given[index]
    if type(from) == "table" or type(from) == "userdata" then
      for key, item in pairs(from) do
        if is_object(item) and is_object(merged[key]) then
          merged[key] = object.merge(merged[key], item)
        else
          merged[key] = item
        end
      end
    end
  end
  return merged
end

list = {}

function list.map(items, change)
  local made = array()
  for index, item in ipairs(items) do
    made[index] = change(item, index)
  end
  return made
end

function list.filter(items, keep)
  local made = array()
  for index, item in ipairs(items) do
    if keep(item, index) then
      made[#made + 1] = item
    end
  end
  return made
end

-- `items` with the arrays inside it replaced by their items, to `depth` levels, or
-- every level without one.
function list.flatten(items, depth)
  local made = array()
  local function add(from, left)
    for _, item in ipairs(from) do
      if is_array(item) and left ~= 0 then
        add(item, left and left - 1)
      else
        made[#made + 1] = item
      end
    end
  end
  add(items, depth)
  return made
end

-- The items of `items` without repeats, in the order first seen. Tables are compared
-- by their JSON text.
function list.unique(items)
  local made, seen = array(), {}
  for _, item in ipairs(items) do
    local mark = type(item) == "table" and json.encode(item) or item
    if not seen[mark] then
      seen[mark] = true
      made[#made + 1] = item
    end
  end
  return made
end

-- The items from position `first` to `last`, where a negative position counts from
-- the end and `last` may be left out.
function list.slice(items, first, last)
  local count = #items
  first = first or 1
  last = last or count
  if first < 0 then first = count + 1 + first end
  if last < 0 then last = count + 1 + last end
  local made = array()
  for index = math.max(first, 1), math.min(last, count) do
    made[#made + 1] = items[index]
  end
  return made
end

function list.sum(items)
  local total = 0
  for _, item in ipairs(items) do
    if item ~= null then
      total = total + item
    end
  end
  return total
end

function list.reverse(items)
  local made = array()
  for index = #items, 1, -1 do
    made[#made + 1] = items[index]
  end
  return made
end

-- The position of the first item equal to `wanted`, or nil.
function list.index(items, wanted)
  for index, item in ipairs(items) do
    if item == wanted then
      return index
    end
  end
  return nil
end

function list.contains(items, wanted)
  return list.index(items, wanted) ~= nil
end

-- A sorted copy of `items`, ordered by `before(a, b)` if it is given.
function list.sort(items, before)
  local made = list.slice(items)
  table.sort(made, before)
  return made
end

-- One array of the items of each argument.
function list.concat(...)
  local made = array()
  local given = table.pack(...)
  for index = 1, given.n do
    for _, item in ipairs(given[index]) do
      made[#made + 1] = item
    end
  end
  return made
end
