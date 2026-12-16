# Schemas

A schema names the fields a row has and the type of each. It converts rows to those
types, and fails on rows that do not fit:

```lua
local order = schema {
  id       = types.integer,
  customer = types.text { max = 80 },
  qty      = types.integer { min = 1 },
  price    = types.money,
  placed   = types.date,
  status   = types.enum { "new", "paid", "shipped" },
  note     = types.optional(types.text),
  lines    = types.list(schema { sku = types.text, n = types.integer }) { min = 1 },
}
return input:schema(order)
```

- `types` holds `integer`, `number`, `text`, `boolean`, `any`, and hawk's kinds:
  `decimal`, `money`, `date`, `time`, `datetime`, `timestamp`, `duration`, `uuid`,
  `ip`, `int128` and `bytes`. A name it lacks is an error where it is written, so
  `types.intger` fails at once. `local t = types` shortens it.
- Calling a type with options narrows it: `min` and `max` bound a number, or the length
  of text or a list, and `matches` is a regular expression that text must match.
- More options work on any type:
  - `default` fills in a missing field: a value, or a function called with nothing,
    e.g. `types.text { default = "new" }`. A field the row lacks, or empty CSV text,
    is missing. An explicit `null` is not, as in SQL. `types.integer { serial = true }`
    takes the next number of a sequence that starts at 1, also on rows that then fail.
  - `check` is a function that gives false for a value that does not fit:
    `types.integer { check = |v => v % 2 == 0| }`. It is passed the value and the
    row, so `|v, row => v >= row.starts|` compares fields, and a lambda without
    parameters sees the row's fields by name: `|qty % 2 == 0|`. A table names them,
    e.g. `check = { even = |v => v % 2 == 0| }`, so that a problem says
    `fails check even`. A null value passes, as in SQL.
  - `generated` computes a field from the row, e.g.
    `total = types.decimal { generated = |qty * price| }`. A row cannot give it.
  - `description` describes the field.

  `types.decimal { places = 2 }` rounds to two places, half away from zero.
- The second argument of `schema()` takes `strict`, `check` for checks of the whole
  row, e.g. `{ check = { dated = |ends >= starts| } }`, `key`, the field or list of
  fields that names a row, `unique` and `index`, which a store's table keeps (see
  [Stores](stores.md)), and `description`.
- Each row is filled in, converted and bounded, then its generated fields are
  computed, then its fields are checked, and then the row.
- `types.optional(t)` may be missing or null; every other field is required unless it
  has a default.
  `types.enum { ... }` is one of its labels, `types.list(t)` a list of `t`, and a
  schema used as a type is an object.
- A field the schema lacks is a problem, as is a missing required one.
- Values are converted: the text `"5"` is the integer 5, and `"2026-01-02"` a date.
  `schema({ ... }, { strict = true })` takes a typed value, as JSON has, only as its
  own kind, so the JSON string `"5"` is not an integer. Untyped text, as CSV and
  query strings give, is converted either way.
- `stream:schema(order)` passes on rows that fit, with the schema's fields in its
  order. Once a row does not fit, it reads on for up to 100 problems and fails with
  them, e.g. `row 3: qty: is below 1`.
- `order:check(row)` gives the row converted, or `nil` and a list of problems, each
  with `field` and `message`.
