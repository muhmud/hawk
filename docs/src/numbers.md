# Numbers

A number in the data is one of three kinds, by how it is written:

| Written | Kind | Arithmetic |
| --- | --- | --- |
| `42` | integer | exact |
| `2.50` | `decimal` | exact, at any size |
| `1e3`, `2.5E-7` | float | binary floating point |

- A decimal keeps its digits, so `2.50` is written back as `2.50`, and `0.1 + 0.2` on
  two columns is `0.3`. A result has the decimal places its working gives:
  `4 * 2.5` is `10.0`, and a sum of prices with two places has two.
- A decimal that meets a plain number gives a decimal: `price * 0.1` is exact. Two
  plain numbers in a program are Lua's own, so `0.1 + 0.2` written out in full is the
  float `0.30000000000000004`.
- Two integers divide to a decimal, so `7 / 2` is `3.5` and `qty / 3` on an integer
  column is exact. `//` keeps an integer. A float on either side gives a float, so
  `7.0 / 2` is the float `3.5`.
- A division that does not come out is rounded to 34 significant digits, so an
  average may be `2.666666666666666666666666666666667`. `round(value, 2)` gives
  `2.67`, still a decimal, and `format(value, nil, 2)` rounds for display.
- `round()` keeps a value's kind and rounds a half away from zero. A float rounds by
  the digits it prints as, so `round(2.675, 2)` is `2.68`. An aggregate in a
  `select` is rounded in a step after it, as `{ "path", mb = sum("bytes") } { "path",
  mb = |round(mb / 1048576, 2)| }`.
- `//`, `%` and `^` with a whole power are exact. Lua's own functions, such as
  `math.sqrt()`, `math.floor()` and `string.format("%.2f", price)`, take a decimal as
  the nearest float, and `tonumber(price)` gives that float, or an integer for a
  decimal with nothing after the point. `math.abs()`, `math.max()` and `math.min()`
  keep a decimal.
- `type(price)` is `number` for a decimal of up to 16 digits and `userdata` for a
  longer one. `math.type(price)` is `decimal` for the first, and `price.kind` is
  `decimal` for both.
- Decimals, integers and floats compare and group by value: `7`, `7.0` and `7.00` are
  one group.
- As a key of a Lua table, a decimal of up to 16 digits is found by any decimal equal
  to it and by an equal integer: `t[2.50]` is `t[2.5]`, and `t[3.00]` is `t[3]`. A
  float does not find it, and a longer decimal is a key only as itself: use
  `tostring(price)` as the key for those.
- YAML input gives a number as a float before hawk sees it, so `1.10` there is read
  as `1.1`. JSON, CSV and text keep it as written. SQLite `REAL` columns are floats.
