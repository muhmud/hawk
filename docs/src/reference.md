# Reference

Every function, and every method of what they give, with what each takes. The chapters
before this one describe them at more length, and each entry links to its place there.

- A signature is written as a call. A method is written on a name that stands for what
  it belongs to, as `s:where(...)` for a stream `s`.
- `-->` gives what a call gives back, where that is something with methods of its own.
- A program's input is a stream, and each method of a stream is also a function on it:
  `where(...)` is `input:where(...)`.
- In the REPL, `?where` shows an entry, `?orders:where` the entry for what `orders`
  holds, and `??where` the part of the guide it links to.
- The example that ends each entry runs in the REPL after `.sample`, which makes
  `orders` and `customers`, streams of a few rows, and `shop`, a store with `stock`, a
  table keyed by `item`, and `ticks`, a column table. The examples of serving, remote
  stores, databases and archived logs need a server, a database or files.

## Reading and writing {#functions}

### input

```lua
input --> stream
```

The rows of the files on the command line, or of standard input. See [Programs](programs.md).

```lua
input:where(|qty > 2|):head(5)
```

### source

```lua
source(path, { format =, header =, columns =, separator =, comment =, rows =, table =, query = }) --> stream
```

Opens a file as a stream. Every option is optional, and the format is that of the
file's extension unless `format` names one. See [Sorting, matching and state](flow.md).

```lua
people = source("people.csv")
people:head(5)
```

### from

```lua
from { { column = value, ... }, ... } --> stream
```

A stream of the rows of a Lua table, each a table of named columns. One table of named
columns is one row. See [Combining and reshaping](combining.md).

```lua
from { { name = "ann", age = 31 }, { name = "bob", age = 27 } }
```

### print

```lua
print(...)
```

Writes its values to standard output, separated by tabs, in order with the rows written
there. See [Formats](formats.md).

```lua
print("orders:", 6, "customers:", 3)
```

### exit

```lua
exit(status)
```

Ends the run, once the rows read so far have passed through the program and its
outputs are written. See [Formats](formats.md).

```lua
orders:each(function(r) if r.qty < 0 then exit(1) end end)
```

### env

```lua
env.NAME
```

An environment variable, read as a field of text is, or nil when it is not set. See
[Sorting, matching and state](flow.md).

```lua
env.HOME
```

### at

```lua
at.row, at.input_row, at.input
```

The row being processed: its number in its source, its number in its input, and the
name of the input. See [Sorting, matching and state](flow.md).

```lua
input:select { "id", row = |at.row|, file = |at.input| }
```

### null

```lua
null
```

A missing value, where `nil` cannot be written, as in a field of a new table. See
[Sorting, matching and state](flow.md).

```lua
from { { name = "ann", city = null }, { name = "bob", city = "York" } }
```

### workers

```lua
workers(n)
```

Runs `n` copies of the part it is called first in, up to 256. See
[Parts and workers](parts.md).

```lua
workers(4)
```

## Aggregates {#aggregates}

### count

```lua
count(column) --> aggregate
```

How many rows have a value in the column, or how many rows there are for `count()`. See
[Aggregates and windows](aggregates.md).

```lua
orders { "customer", n = count() }
```

### count_distinct

```lua
count_distinct(column) --> aggregate
```

How many different values the column has. See [Combining and reshaping](combining.md).

```lua
orders { "customer", items = count_distinct("item") }
```

### sum

```lua
sum(column) --> aggregate
```

The sum of the column's values, or 0 when there are none. See
[Aggregates and windows](aggregates.md).

```lua
orders { "customer", qty = sum("qty") }
```

### avg

```lua
avg(column) --> aggregate
```

The mean of the column's values. See [Aggregates and windows](aggregates.md).

```lua
orders { "item", average = avg("qty") }
```

### min

```lua
min(column) --> aggregate
```

The least of the column's values. See [Aggregates and windows](aggregates.md).

```lua
orders { "customer", first_day = min("day") }
```

### max

```lua
max(column) --> aggregate
```

The greatest of the column's values. See [Aggregates and windows](aggregates.md).

```lua
orders { "customer", most = max("qty") }
```

### first

```lua
first(column) --> aggregate
```

The first value of the column in each group. See [Aggregates and windows](aggregates.md).

```lua
orders { "customer", first_item = first("item") }
```

### last

```lua
last(column) --> aggregate
```

The last value of the column in each group. See [Aggregates and windows](aggregates.md).

```lua
orders { "customer", last_item = last("item") }
```

### median

```lua
median(column) --> aggregate
```

The middle of the column's values. See [Combining and reshaping](combining.md).

```lua
orders { "item", middle = median("qty") }
```

### percentile

```lua
percentile(column, fraction) --> aggregate
```

The value below which that fraction of the column's values fall, as
`percentile("ms", 0.95)`. See [Combining and reshaping](combining.md).

```lua
orders { p90 = percentile("qty", 0.9) }
```

### stddev

```lua
stddev(column) --> aggregate
```

The standard deviation of a sample of the column's values. See
[Combining and reshaping](combining.md).

```lua
orders { "item", spread = stddev("qty") }
```

### variance

```lua
variance(column) --> aggregate
```

The variance of a sample of the column's values. See
[Combining and reshaping](combining.md).

```lua
orders { "item", spread = variance("qty") }
```

### collect

```lua
collect([column]) --> aggregate
```

The column's values as an array, or with no column the rows themselves. See [Combining and reshaping](combining.md).

```lua
orders { "customer", items = collect("item") }
```

### string_agg

```lua
string_agg(column, separator) --> aggregate
```

The column's values as one text, with `separator` between them. See
[Combining and reshaping](combining.md).

```lua
orders { "customer", items = string_agg("item", ", ") }
```

### all

```lua
all(column) --> aggregate
```

Whether every value of the column is true. See [Combining and reshaping](combining.md).

```lua
orders:update { big = |qty > 2| } { "customer", always_big = all("big") }
```

### any

```lua
any(column) --> aggregate
```

Whether any value of the column is true. See [Combining and reshaping](combining.md).

```lua
orders:update { big = |qty > 2| } { "customer", ever_big = any("big") }
```

## Windows {#windows}

### row_number

```lua
row_number() --> aggregate
```

The row's place in its window, from 1. See [Aggregates and windows](aggregates.md).

```lua
orders { "customer", "id", n = row_number():window { by = "customer", order = "id" } }
```

### rank

```lua
rank() --> aggregate
```

The row's place in the `order` of its window, shared by equal rows, with places skipped
after them. See [Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", place = rank():window { order = desc "qty" } }
```

### dense_rank

```lua
dense_rank() --> aggregate
```

The row's place in the `order` of its window, shared by equal rows, with no places
skipped. See [Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", place = dense_rank():window { order = desc "qty" } }
```

### percent_rank

```lua
percent_rank() --> aggregate
```

The row's rank as a fraction of its window. See [Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", fraction = percent_rank():window { order = "qty" } }
```

### cume_dist

```lua
cume_dist() --> aggregate
```

The fraction of its window's rows that come at or before the row. See
[Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", fraction = cume_dist():window { order = "qty" } }
```

### ntile

```lua
ntile(n) --> aggregate
```

Which of `n` equal parts of its window the row is in. See
[Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", half = ntile(2):window { order = "qty" } }
```

### lag

```lua
lag(column, n, default) --> aggregate
```

The value of the column `n` rows before, 1 unless given, or `default` where there is no
such row. See [Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", before = lag("qty"):window { order = "id" } }
```

### lead

```lua
lead(column, n, default) --> aggregate
```

The value of the column `n` rows after, 1 unless given, or `default` where there is no
such row. See [Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", after = lead("qty", 1, 0):window { order = "id" } }
```

### first_value

```lua
first_value(column) --> aggregate
```

The value of the column in the first row of the frame. See
[Aggregates and windows](aggregates.md).

```lua
orders { "customer", "id", first_id = first_value("id"):window { by = "customer", order = "id" } }
```

### last_value

```lua
last_value(column) --> aggregate
```

The value of the column in the last row of the frame. See
[Aggregates and windows](aggregates.md).

```lua
orders {
  "customer", "id",
  last_id = last_value("id"):window { by = "customer", order = "id", following = unbounded },
}
```

### nth_value

```lua
nth_value(column, n) --> aggregate
```

The value of the column in the `n`th row of the frame, counted from its end when `n` is
negative. See [Aggregates and windows](aggregates.md).

```lua
orders {
  "id", "qty",
  second = nth_value("qty", 2):window { order = "id", preceding = unbounded, following = unbounded },
}
```

### unbounded

```lua
unbounded
```

A frame that reaches the end of its window, as `preceding = unbounded`. See
[Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", so_far = sum("qty"):window { order = "id", preceding = unbounded } }
```

## What an aggregate does {#aggregate}

### window

```lua
a:window { by =, order =, preceding =, following =, unit =, exclude =, ignore_nulls = } --> aggregate
```

Works the aggregate out for each row from the rows around it, so a `select` gives a row
for each row. See [Aggregates and windows](aggregates.md).

```lua
orders { "id", "qty", moving = avg("qty"):window { order = "id", preceding = 2 } }
```

### over

```lua
a:over(column, ...) --> aggregate
```

Gives each row the aggregate of every row with the same values in those columns, or of
every row. See [Aggregates and windows](aggregates.md).

```lua
orders { "id", "customer", "qty", of_customer = sum("qty"):over("customer") }
```

### where

```lua
a:where(condition) --> aggregate
```

Takes in only the rows that pass the condition, as SQL's `FILTER (WHERE ...)`. See
[Aggregates and windows](aggregates.md).

```lua
orders { "customer", pens = sum("qty"):where |item == "pen"| }
```

### filter

```lua
a:filter(condition) --> aggregate
```

Another name for `where`. See [Aggregates and windows](aggregates.md).

```lua
orders { "customer", inks = count():filter |item == "ink"| }
```

### as

```lua
a:as(template) --> aggregate
```

Names the columns an aggregate of a `matching` pattern gives: `{}` is the name of each.
See [Programs](programs.md).

```lua
orders { "customer", sum(matching "^(qty|price)$"):as "total_{}" }
```

## Columns {#columns-of-a-step}

### desc

```lua
desc(column)
```

Sorts by the column from high to low. See [Sorting, matching and state](flow.md).

```lua
orders:sort { desc "qty" }
```

### nulls_first

```lua
nulls_first(column)
```

Sorts the missing values of the column first. See [Sorting, matching and state](flow.md).

```lua
from { { n = 2 }, { n = null }, { n = 1 } }:sort { nulls_first "n" }
```

### matching

```lua
matching(pattern) --> pattern
```

Every column whose name matches a regular expression, or every column when none is
given, wherever a step lists columns. See [Programs](programs.md).

```lua
orders { "id", matching "^(qty|price)$" }
```

### cast

```lua
cast(column, type, ...)
```

The column converted to a type, as `cast("id", uuid)`, with what follows the type given
to it. See [Types](types.md).

```lua
orders { "id", price = cast("price", decimal) }
```

### bucket

```lua
bucket(column, size)
```

The start of the span of time, of length `size`, that the column's value falls in. See
[Types](types.md).

```lua
ticks:rows() { day = bucket("at", days(1)), top = max("price") }
```

## What a pattern does {#pattern}

### as

```lua
p:as(template) --> pattern
```

Names the columns the pattern chooses: `{}` is the name and `{1}` the first group of the
pattern. See [Programs](programs.md).

```lua
orders { "id", matching("^(qty|price)$"):as "order_{}" }
```

## Values {#values}

### decimal

```lua
decimal(value)
```

An exact number of any size. See [Types](types.md).

```lua
decimal("0.1") + decimal("0.2")
```

### int128

```lua
int128(value)
```

A whole number of up to 128 bits. See [Types](types.md).

```lua
int128("170141183460469231731687303715884105727")
```

### money

```lua
money(amount, currency, places, rounding)
```

A decimal in a currency, rounded to `places` when they are given. See [Types](types.md).

```lua
money("19.99", "GBP") * 3
```

### uuid

```lua
uuid(value)
```

A UUID. See [Types](types.md).

```lua
uuid("6f1c2d4e-8a3b-4c5d-9e7f-0a1b2c3d4e5f")
```

### ip

```lua
ip(value)
```

An IPv4 or IPv6 address, or a network such as `10.0.0.0/8`. See [Types](types.md).

```lua
ip("2001:db8::1")
```

### bytes

```lua
bytes(value)
```

The bytes of a text, written as hex. See [Types](types.md).

```lua
bytes("hawk")
```

### timestamp

```lua
timestamp(value, format, zone)
```

A moment, the same everywhere, read as ISO 8601 unless a `strptime` format is given. See
[Types](types.md).

```lua
timestamp("02/03/2026 09:30", "%d/%m/%Y %H:%M", "Europe/London")
```

### datetime

```lua
datetime(value, format, zone)
```

A date and time with no zone, or the clock in a zone at a timestamp. See
[Types](types.md).

```lua
datetime("2026-03-02 09:30:00")
```

### date

```lua
date(value, format, zone)
```

A date, or the date in a zone at a timestamp. See [Types](types.md).

```lua
date("2026-03-02") + days(30)
```

### time

```lua
time(value, format, zone)
```

A time of day. See [Types](types.md).

```lua
time("09:30")
```

### duration

```lua
duration(value)
```

A length of time, as `"1h 30m"` or a number of seconds. See [Types](types.md).

```lua
duration("1h 30m")
```

### days

```lua
days(n)
```

A duration of `n` days of 24 hours. See [Types](types.md).

```lua
orders:where(|day >= date("2026-03-06") - days(3)|)
```

### hours

```lua
hours(n)
```

A duration of `n` hours. See [Types](types.md).

```lua
timestamp("2026-03-02T09:00:00Z") + hours(3)
```

### minutes

```lua
minutes(n)
```

A duration of `n` minutes. See [Types](types.md).

```lua
hours(1) + minutes(30)
```

### seconds

```lua
seconds(n)
```

A duration of `n` seconds. See [Types](types.md).

```lua
seconds(3600) == hours(1)
```

### enum

```lua
enum { label, ... }
```

A type whose values are the labels, ordered by their place in the list. See
[Types](types.md).

```lua
size = enum { "small", "medium", "large" }
size("medium") < size("large")
```

### format

```lua
format(value, style, places)
```

The text of a value in a chosen form, as a `strftime` pattern for a date. See
[Types](types.md).

```lua
format(date("2026-03-02"), "%d %B %Y")
```

### round

```lua
round(value, places, mode)
```

A number rounded to some decimal places, 0 if none are given, or to tens, hundreds
and so on for negative places. A decimal stays a decimal, money keeps its currency,
and a float stays a float. See [Numbers](numbers.md).

`mode` is how to round, and `up` and `down` mean away from and towards zero:

| Mode | 2.5 | -2.5 | 2.1 |
| --- | --- | --- | --- |
| `half_up` | 3 | -3 | 2 |
| `half_even` | 2 | -2 | 2 |
| `half_down` | 2 | -2 | 2 |
| `up` | 3 | -3 | 3 |
| `down` | 2 | -2 | 2 |
| `ceiling` | 3 | -2 | 3 |
| `floor` | 2 | -3 | 2 |

Without a mode, money rounds as its type does, and anything else is `half_up`.

```lua
round(decimal("2.345"), 2)
```

## What a value has {#value}

### kind

```lua
v.kind
```

The name of the value's type, as `decimal` or `date`. See [Numbers](numbers.md).

```lua
decimal("1.5").kind
```

### amount

```lua
m.amount
```

The amount of money, as a decimal. See [Types](types.md).

```lua
money("19.99", "GBP").amount
```

### currency

```lua
m.currency
```

The currency of money. See [Types](types.md).

```lua
money("19.99", "GBP").currency
```

### places

```lua
m.places
```

The decimal places money is kept to, if it has any. See [Types](types.md).

```lua
money("19.99", "GBP", 2).places
```

### within

```lua
a:within(network)
```

Whether an IP address is in a network, as `ip(addr):within("10.0.0.0/8")`. See
[Types](types.md).

```lua
ip("10.1.2.3"):within("10.0.0.0/8")
```

### prefix

```lua
n.prefix
```

The length of an IP network's prefix. See [Types](types.md).

```lua
ip("10.0.0.0/8").prefix
```

### year

```lua
t.year, t.month, t.day, t.weekday
```

The parts of a date, where weekday 1 is Monday. See [Types](types.md).

```lua
orders { "id", weekday = |day.weekday| }
```

### hour

```lua
t.hour, t.minute, t.second
```

The parts of a time. See [Types](types.md).

```lua
time("09:30:15").minute
```

### unix

```lua
t.unix
```

A timestamp's seconds since 1970. See [Types](types.md).

```lua
timestamp("2026-03-02T00:00:00Z").unix
```

### seconds

```lua
d.seconds
```

The length of a duration in seconds. See [Types](types.md).

```lua
duration("1h 30m").seconds
```

## Text {#text}

### like

```lua
like(text, pattern)
```

Whether text matches a SQL `LIKE` pattern, where `%` is any text and `_` any character.
See [Combining and reshaping](combining.md).

```lua
orders:where |like(item, "p%")|
```

### matches

```lua
matches(text, pattern)
```

Whether text matches a regular expression. See [Combining and reshaping](combining.md).

```lua
matches("order-42", [[^order-\d+$]])
```

### capture

```lua
capture(text, pattern)
```

The groups of the first find of a regular expression. See
[Combining and reshaping](combining.md).

```lua
capture("order-42", [[order-(\d+)]])
```

### scan

```lua
scan(text, pattern)
```

Every find of a regular expression, as an array. See [Combining and reshaping](combining.md).

```lua
scan("a1 b22 c333", [[\d+]])
```

### split

```lua
split(text, pattern)
```

The parts of text between the finds of a regular expression. See
[Combining and reshaping](combining.md).

```lua
split("pen, ink,pad", [[,\s*]])
```

### replace

```lua
replace(text, pattern, with)
```

Text with each find of a regular expression replaced, where `$1` is the first group. See
[Combining and reshaping](combining.md).

```lua
replace("2026-03-02", [[(\d+)-(\d+)-(\d+)]], "$3/$2/$1")
```

## Nested values {#nested}

### array

```lua
array { value, ... }
```

A table marked as an array, so that it is written as one; `array()` is a new empty one.
A plain `{}` is written as an object. See [Formats](formats.md).

```lua
json.encode { tags = array(), sizes = array { 1, 2 } }
```

### get

```lua
get(value, path)
```

The value at a path, as `get(v, "a.b[2]")`, or nil. `[-1]` is the last item. See
[Formats](formats.md).

```lua
get({ a = { b = { 10, 20 } } }, "a.b[2]")
```

### set

```lua
set(value, path, x)
```

The value with `x` at the path, making the objects missing on the way. See
[Formats](formats.md).

```lua
set({}, "a.b", 1)
```

### del

```lua
del(value, path)
```

The value with what is at the path removed. See [Formats](formats.md).

```lua
del({ a = 1, b = 2 }, "b")
```

### has

```lua
has(row, field)
```

Whether a row or a table has a field, null or not. See [Formats](formats.md).

```lua
has({ a = null }, "a")
```

### walk

```lua
walk(value, function)
```

A copy of a value with the function applied to every value inside, innermost first, and
then to the whole. See [Formats](formats.md).

```lua
walk({ 1, { 2, 3 } }, |v => type(v) == "number" and v * 10 or v|)
```

### paths

```lua
paths(value)
```

The path of every value inside a value, as `{ "a", "a.b", "a.b[1]" }`. See
[Formats](formats.md).

```lua
paths { a = { b = { 1, 2 } } }
```

### keys

```lua
keys(value)
```

The keys of a value, as an array. See [Formats](formats.md).

```lua
keys { a = 1, b = 2 }
```

### values

```lua
values(value)
```

The values of a value, as an array. See [Formats](formats.md).

```lua
values { a = 1, b = 2 }
```

### entries

```lua
entries(value)
```

The fields of a value, as an array of `{ key =, value = }`. See [Formats](formats.md).

```lua
entries { a = 1, b = 2 }
```

### object

```lua
object(list)
```

The object made from an array of `{ key =, value = }`, as `entries()` gives. See
[Formats](formats.md).

```lua
object { { key = "a", value = 1 }, { key = "b", value = 2 } }
```

## JSON {#json}

### decode

```lua
json.decode(text)
```

The value that JSON text holds. See [Formats](formats.md).

```lua
json.decode('{"a": [1, 2]}').a[2]
```

### encode

```lua
json.encode(value, pretty)
```

The JSON text of a value, on one line, or indented when `pretty` is true. See [Formats](formats.md).

```lua
json.encode({ a = array { 1, 2 } }, true)
```

## Lists {#list}

### concat

```lua
list.concat(a, b, ...)
```

One array of the items of several. See [Formats](formats.md).

```lua
list.concat({ 1, 2 }, { 3 })
```

### contains

```lua
list.contains(items, value)
```

Whether an array holds a value. See [Formats](formats.md).

```lua
list.contains({ "pen", "ink" }, "ink")
```

### filter

```lua
list.filter(items, function)
```

An array of the items the function accepts. See [Formats](formats.md).

```lua
list.filter({ 1, 2, 3, 4 }, |n => n % 2 == 0|)
```

### flatten

```lua
list.flatten(items, depth)
```

The items of the arrays inside, at every depth or down to `depth`. See [Formats](formats.md).

```lua
list.flatten { 1, { 2, { 3 } } }
```

### index

```lua
list.index(items, value)
```

Where an item is in an array, or nil. See [Formats](formats.md).

```lua
list.index({ "pen", "ink" }, "ink")
```

### map

```lua
list.map(items, function)
```

An array of what the function gives for each item. See [Formats](formats.md).

```lua
list.map({ 1, 2, 3 }, |n => n * n|)
```

### reverse

```lua
list.reverse(items)
```

A copy of an array, reversed. See [Formats](formats.md).

```lua
list.reverse { 1, 2, 3 }
```

### slice

```lua
list.slice(items, from, to)
```

The items from one position to another, as `list.slice(a, 2, -1)`. See [Formats](formats.md).

```lua
list.slice({ 1, 2, 3, 4 }, 2, -1)
```

### sort

```lua
list.sort(items)
```

A sorted copy of an array. See [Formats](formats.md).

```lua
list.sort { 3, 1, 2 }
```

### sum

```lua
list.sum(items)
```

The total of the items. See [Formats](formats.md).

```lua
list.sum { 1, 2, 3 }
```

### unique

```lua
list.unique(items)
```

A copy of an array without repeats. See [Formats](formats.md).

```lua
list.unique { "a", "b", "a" }
```

## Objects {#object}

### merge

```lua
object.merge(a, b, ...)
```

A new object in which later arguments win, and objects under the same key are merged.
See [Formats](formats.md).

```lua
object.merge({ a = 1, b = { x = 1 } }, { b = { y = 2 } })
```

## Streams {#stream}

A stream is rows to be read, as `source()`, `from()` and a table's `rows()` give. Its
steps give new streams and read nothing until the stream is written, or read by
`each()` or `reduce()`.

### where

```lua
s:where(condition, { name = aggregate:over(column) }) --> stream
```

The rows for which the condition is true: a lambda such as `|qty > 1|`, a function of
the row, or a string of Lua. See [Programs](programs.md).

```lua
orders:where |qty > 2 and item == "pen"|
```

### filter

```lua
s:filter(condition) --> stream
```

Another name for `where`. See [Programs](programs.md).

```lua
orders:filter(function(r) return r.customer ~= "bob" end)
```

### select

```lua
s:select { column, name = expression, matching "regex", ... } --> stream
```

The columns listed, renamed or computed, in the order written. With an aggregate among
them it gives a row for each group. See [Programs](programs.md).

```lua
orders:select { "customer", total = |qty * price| }
```

### update

```lua
s:update { name = expression, ... } --> stream
```

Every column of the row, with the ones in the table added or replaced. A function
changes a copy of the row. See [Programs](programs.md).

```lua
orders:update { total = |qty * price| }
```

### drop

```lua
s:drop { column, ... } --> stream
```

Every column but the ones listed, by name or position. See [Programs](programs.md).

```lua
orders:drop { "day", "price" }
```

### map

```lua
s:map(function(r, state, emit) ... end) --> stream
```

`update` with a function that may also return `false` to drop the row, and give
`emit` rows to add. See [Programs](programs.md).

```lua
orders:map(function(r)
  if r.qty < 2 then return false end
  r.total = r.qty * r.price
  return r
end)
```

### insert

```lua
s:insert({ row, ... } or stream or function(r, state, emit) ... end) --> stream
```

The rows with more added: rows of a table, a stream's, or what a function gives for each
row. See [Programs](programs.md).

```lua
orders:insert { { id = 7, customer = "dan", item = "pad", qty = 1, price = 4.0 } }
```

### merge

```lua
s:merge(other, { key = column, matched = true, unmatched = true }) --> stream
```

The rows, each changed by the rows of `other` with its key, then the rows of `other`
whose keys it lacks. See [Programs](programs.md).

```lua
orders:merge(from { { id = 2, qty = 5 }, { id = 9, qty = 1 } }, { key = "id" })
```

### each

```lua
s:each(function(r, state) ... end)
```

Runs the stream now, and calls the function with each row. See [Programs](programs.md).

```lua
orders:each(function(r) print(r.customer, r.qty) end)
```

### format

```lua
s:format(template, column, ...) --> stream
```

Each row as one value of text, by a `string.format()` template or one that names
columns in braces. See [Programs](programs.md).

```lua
orders:format("{customer} bought {qty} of {item}")
```

### sort

```lua
s:sort { column, desc "column", nulls_first "column", ... } --> stream
```

The rows ordered by the listed columns. See [Sorting, matching and state](flow.md).

```lua
orders:sort { "customer", desc "qty" }
```

### head

```lua
s:head(n) --> stream
```

The first `n` rows, and the input is read no further than they need. See
[Sorting, matching and state](flow.md).

```lua
orders:head(3)
```

### live

```lua
s:live { from = "start" | "end" } --> stream
```

The stream kept up to date as rows are added to its input, until Ctrl-C. On a
terminal the table is drawn again as it changes, changed values are lit for a second,
and a row that moved up or down is marked. Elsewhere each change is written as it
happens. `from = "end"` reads only what is added to a file from now on. See
[Inputs and outputs](inputs-and-outputs.md).

```lua
source("access.log"):select { ip = 1, hits = count() }:sort { desc "hits" }:head(10):live()
```

### tail

```lua
s:tail(n) --> stream
```

The last `n` rows. See [Combining and reshaping](combining.md).

```lua
orders:tail(2)
```

### skip

```lua
s:skip(n) --> stream
```

Every row but the first `n`. See [Combining and reshaping](combining.md).

```lua
orders:skip(4)
```

### sample

```lua
s:sample(n or fraction, seed) --> stream
```

That many rows chosen at random, or each row with that probability. A seed gives the
same rows each run. See [Combining and reshaping](combining.md).

```lua
orders:sample(3, 42)
```

### distinct

```lua
s:distinct({ column, ... }) --> stream
```

The rows without repeats, or the first row for each value of the columns given. See
[Sorting, matching and state](flow.md).

```lua
orders:distinct { "customer" }
```

### reduce

```lua
s:reduce(initial, |total, r => ...|) --> stream
```

One value worked out from every row, from `initial` on. See
[Sorting, matching and state](flow.md).

```lua
orders:reduce(0, |total, r => total + r.qty|)
```

### match

```lua
s:match(condition) action ... --> stream
```

Each row given to the first rule it passes, where a rule is a condition followed by a
`select` table or a function. See [Sorting, matching and state](flow.md).

```lua
orders:match "qty >= 10" { "id", size = |"bulk"| } { "id", size = |"small"| }
```

### match_all

```lua
s:match_all(condition) action ... --> stream
```

`match`, where a row goes to every rule it passes. See
[Sorting, matching and state](flow.md).

```lua
orders:match_all "item == 'pen'" { "id", tag = |"pen"| } "qty > 2" { "id", tag = |"big"| }
```

### between

```lua
s:between(start, finish) --> stream
```

The rows from one that meets the first condition to the next that meets the second,
both included, as awk's `/start/,/stop/`. See [Sorting, matching and state](flow.md).

```lua
orders:between(|id == 2|, |id == 4|)
```

### stop

```lua
s:stop(condition) --> stream
```

Drops the rest of an input from the first row that passes the condition. See
[Sorting, matching and state](flow.md).

```lua
orders:stop |item == "pad"|
```

### begin

```lua
s:begin(function(columns) ... end) --> stream
```

Runs before the first row, and what it returns is the state that later steps are
given. See [Sorting, matching and state](flow.md).

```lua
orders:begin(|columns => { seen = 0 }|):map(function(r, state)
  state.seen = state.seen + 1
  r.n = state.seen
  return r
end)
```

### finish

```lua
s:finish(function(state, emit) ... end) --> stream
```

Runs after the last row, and adds the rows it gives `emit`. See
[Sorting, matching and state](flow.md).

```lua
orders:begin(|columns => { qty = 0 }|):map(function(r, state)
  state.qty = state.qty + r.qty
  return false
end):finish(function(state, emit) emit { qty = state.qty } end)
```

### expect

```lua
s:expect { column, ... } --> stream
```

States the columns of the stream, and fails on a row with others. See
[Sorting, matching and state](flow.md).

```lua
orders:expect { "id", "customer", "item", "qty", "price", "day" }
```

### schema

```lua
s:schema(schema) --> stream
```

The rows converted to fit a schema, which fails with the problems of those that do not.
See [Schemas](schemas.md).

```lua
orders:schema(schema {
  id = types.integer, customer = types.text, item = types.text,
  qty = types.integer { min = 1 }, price = types.number, day = types.date,
})
```

### join

```lua
s:join(other, keys, [renames]) --> stream
```

Pairs the rows of two streams whose keys are equal, and gives only rows with a pair.
`keys` is a column that both have, or a table in which a listed entry is a column both
have and `name = column` pairs a column of the stream with one of `other`, or a
function of the two rows that a pair must pass, as `|o, c => o.id == c.id and o.at >=
c.since|`. `renames`
gives columns of `other` new names, or `false` to drop them, and a column of `other`
whose name the stream has must be renamed or dropped. See
[Combining and reshaping](combining.md).

```lua
people = customers:select { name = "customer", "city" }
orders:join(people, { customer = "name" })
```

### left_join

```lua
s:left_join(other, keys, [renames]) --> stream
```

As `join`, and also the rows of the stream without a pair, with nulls for the columns
of `other`.

```lua
orders:left_join(customers, "customer")
```

### right_join

```lua
s:right_join(other, keys, [renames]) --> stream
```

As `join`, and also the rows of `other` without a pair, last.

```lua
orders:right_join(customers, "customer")
```

### full_join

```lua
s:full_join(other, keys, [renames]) --> stream
```

As `join`, and also the rows of either stream without a pair.

```lua
orders:full_join(customers, "customer")
```

### semi_join

```lua
s:semi_join(other, keys) --> stream
```

The rows of the stream that have a pair in `other`, each once and as it is.

```lua
orders:semi_join(customers, "customer")
```

### anti_join

```lua
s:anti_join(other, keys) --> stream
```

The rows of the stream that have no pair in `other`.

```lua
orders:anti_join(customers, "customer")
```

### cross_join

```lua
s:cross_join(other, [renames]) --> stream
```

Every row of the stream with every row of `other`.

```lua
orders:head(2):cross_join(customers:head(2), { customer = "who" })
```

### concat

```lua
s:concat(other) --> stream
```

The rows of the stream, then those of `other`. See [Combining and reshaping](combining.md).

```lua
orders:head(1):concat(orders:tail(1))
```

### union

```lua
s:union(other) --> stream
```

The rows of either stream, once each. See [Combining and reshaping](combining.md).

```lua
orders { "customer" }:union(customers { "customer" })
```

### intersect

```lua
s:intersect(other) --> stream
```

The rows both streams have. See [Combining and reshaping](combining.md).

```lua
orders { "customer" }:intersect(customers { "customer" })
```

### except

```lua
s:except(other) --> stream
```

The rows of the stream that `other` does not have. See
[Combining and reshaping](combining.md).

```lua
customers { "customer" }:except(orders { "customer" })
```

### summarize

```lua
s:summarize({ statistic, ... }) --> stream
```

A row for each column, holding statistics of its values, such as its type, nulls and
median. See [Combining and reshaping](combining.md).

```lua
orders:summarize()
```

### rollup

```lua
s:rollup() --> stream
```

After a `select` with aggregates, adds subtotals for each leading part of its keys. See
[Combining and reshaping](combining.md).

```lua
orders { "customer", "item", qty = sum("qty") }:rollup()
```

### cube

```lua
s:cube() --> stream
```

After a `select` with aggregates, adds subtotals for every set of its keys. See
[Combining and reshaping](combining.md).

```lua
orders { "customer", "item", qty = sum("qty") }:cube()
```

### grouping_sets

```lua
s:grouping_sets { { column, ... }, ... } --> stream
```

After a `select` with aggregates, adds subtotals for the sets of keys listed. See
[Combining and reshaping](combining.md).

```lua
orders { "customer", "item", qty = sum("qty") }:grouping_sets { { "customer" }, { "item" } }
```

### pivot

```lua
s:pivot { column, on = column, value = aggregate, columns = { ... } } --> stream
```

Turns the values of one column into columns. See [Combining and reshaping](combining.md).

```lua
orders:pivot { "customer", on = "item", value = sum("qty") }
```

### unpivot

```lua
s:unpivot { column, ..., name = column, value = column } --> stream
```

Turns columns into rows of a name and a value. See [Combining and reshaping](combining.md).

```lua
orders { "id", "qty", "price" }:unpivot { "qty", "price", name = "measure", value = "amount" }
```

### unnest

```lua
s:unnest(column, { keep_empty = true }) --> stream
```

A row for each item of an array column. See [Combining and reshaping](combining.md).

```lua
from { { id = 1, items = array { "pen", "ink" } } }:unnest("items")
```

### snapshot

```lua
s:snapshot() --> stream
```

Reads the stream once, at its first use, and holds its rows for later ones. See
[The REPL](repl.md).

```lua
big = orders:where(|qty > 2|):snapshot()
big { "customer", n = count() }
```

### threads

```lua
s:threads(n) --> stream
```

How many threads read the stream's Parquet or CSV source. See [Formats](formats.md).

```lua
source("events.parquet"):threads(8) { "kind", n = count() }
```

### explain

```lua
s:explain()
```

How a read of a store's table finds its rows: by its key, by an index, or by reading
every row. See [Stores](stores.md).

```lua
stock:rows():where(|item == "pen"|):explain()
```

### write

```lua
s:write(path, { format =, header =, separator =, style =, pretty = })
```

Writes the stream to a file once the program ends, or to standard output with no path.
`{column}` in the path sends each row to the file it names. See
[Sorting, matching and state](flow.md).

```lua
orders:where(|qty > 2|):write("big.json", { pretty = true })
```

## Stores {#store-functions}

### store

```lua
store(dir, { keep =, segment =, checkpoint =, sync =, read_only =, archive =, bases =, mirrors = }) --> store
```

Opens the store in a directory, making it if there is none. `store()` is one that lasts
as long as the program. See [Stores](stores.md).

```lua
shop = store("shop", { keep = "7d" })
```

### schema

```lua
schema({ field = type, ... }, { key =, unique =, index =, check =, strict =, description = }) --> schema
```

The fields a row has and the type of each, which converts rows and fails on those that
do not fit. See [Schemas](schemas.md).

```lua
person = schema({ name = types.text, age = types.optional(types.integer) }, { key = "name" })
person:check { name = "ann", age = "31" }
```

### types

```lua
types.integer, types.text, types.optional(t), ...
```

The types of a schema's fields. See [Schemas](schemas.md).

```lua
schema { qty = types.integer { min = 0 }, note = types.optional(types.text) }
```

### mirror

```lua
mirror(url, dir, { name =, token =, live =, replace = }) --> store
```

A copy of a store that another hawk serves, kept up to date. It refuses writes. See
[Mirrors](mirrors.md).

```lua
copy = mirror("hawk://primary:7070", "shop-copy", { name = "shop" })
```

### logs

```lua
logs(sources, store) --> logs
```

Reads archived segments of a store's log, without the store. See [Stores](stores.md).

```lua
past = logs({ "/backups/shop" }, shop)
```

### transactions

```lua
transactions(store, { name = participant, ... }) --> manager
```

Makes one transaction of writes to several stores, which commits everywhere or nowhere.
See [Transactions across stores](transactions.md).

```lua
tm = transactions(shop, { bank = connect("hawk://db2:7070/bank") })
```

### star

```lua
star(olap, { name =, from =, fact = { table =, order =, keys =, measures = }, dimensions = }) --> star
```

A star schema in `olap`, kept from the tables of `from` by a follower: a keyed column
table of the fact named `name`, and a keyed table of each dimension named
`name_dimension`. A dimension with `history = true` keeps each version of its rows.
`star:rows()` is the fact with each dimension's columns. See [Stores](stores.md).

```lua
lines = shop:table("lines", schema({ id = types.integer, at = types.timestamp, item = types.text, qty = types.integer }, { key = "id" }))
lines:insert { id = 1, at = timestamp("2026-03-02T09:00:00Z"), item = "pen", qty = 3 }
sales = star(store(), {
  name = "sales",
  from = shop,
  fact = { table = "lines", order = "at", keys = { item = "item", day = |date(at)| }, measures = { qty = sum("qty") } },
  dimensions = { item = { table = "stock", columns = { "name" } }, day = { calendar = { from = "2026-01-01", to = "2026-12-31" } } },
})
sales:rows():select { "id", "qty", "item_name", "day_weekday" }:write()
```

## Types {#types}

### integer

```lua
types.integer { min =, max =, default =, serial =, check =, generated = }
```

A whole number. Calling a type with options narrows it. See [Schemas](schemas.md).

```lua
schema({ qty = types.integer { min = 1 } }):check { qty = "3" }
```

### number

```lua
types.number
```

A number. See [Schemas](schemas.md).

```lua
schema({ price = types.number }):check { price = "1.5" }
```

### text

```lua
types.text { min =, max =, matches = }
```

Text, where `min` and `max` bound its length. See [Schemas](schemas.md).

```lua
schema({ code = types.text { max = 3 } }):check { code = "abcd" }
```

### boolean

```lua
types.boolean
```

True or false. See [Schemas](schemas.md).

```lua
schema({ paid = types.boolean }):check { paid = true }
```

### any

```lua
types.any
```

Any value. See [Schemas](schemas.md).

```lua
schema({ extra = types.any }):check { extra = { 1, 2 } }
```

### optional

```lua
types.optional(type)
```

A field that may be missing or null. See [Schemas](schemas.md).

```lua
schema({ note = types.optional(types.text) }):check {}
```

### enum

```lua
types.enum { label, ... }
```

One of the labels. See [Schemas](schemas.md).

```lua
schema({ size = types.enum { "s", "m", "l" } }):check { size = "xl" }
```

### list

```lua
types.list(type)
```

A list of values of a type. See [Schemas](schemas.md).

```lua
schema({ tags = types.list(types.text) }):check { tags = { "new", "sale" } }
```

### decimal

```lua
types.decimal { places = }
```

An exact number, rounded to `places` when they are given. See [Schemas](schemas.md).

```lua
schema({ price = types.decimal { places = 2 } }):check { price = "1.005" }
```

### money

```lua
types.money
```

A decimal in a currency. See [Schemas](schemas.md).

```lua
schema({ cost = types.money }):check { cost = money("9.99", "GBP") }
```

### date

```lua
types.date
```

A date. See [Schemas](schemas.md).

```lua
schema({ day = types.date }):check { day = "2026-03-02" }
```

### time

```lua
types.time
```

A time of day. See [Schemas](schemas.md).

```lua
schema({ opens = types.time }):check { opens = "09:00" }
```

### datetime

```lua
types.datetime
```

A date and time with no zone. See [Schemas](schemas.md).

```lua
schema({ at = types.datetime }):check { at = "2026-03-02 09:00:00" }
```

### timestamp

```lua
types.timestamp
```

A moment, the same everywhere. See [Schemas](schemas.md).

```lua
schema({ at = types.timestamp }):check { at = "2026-03-02T09:00:00Z" }
```

### duration

```lua
types.duration
```

A length of time. See [Schemas](schemas.md).

```lua
schema({ took = types.duration }):check { took = "1h 30m" }
```

### uuid

```lua
types.uuid
```

A UUID. See [Schemas](schemas.md).

```lua
schema({ id = types.uuid }):check { id = "6f1c2d4e-8a3b-4c5d-9e7f-0a1b2c3d4e5f" }
```

### ip

```lua
types.ip
```

An IP address or network. See [Schemas](schemas.md).

```lua
schema({ from = types.ip }):check { from = "10.1.2.3" }
```

### int128

```lua
types.int128
```

A whole number of up to 128 bits. See [Schemas](schemas.md).

```lua
schema({ big = types.int128 }):check { big = "170141183460469231731687303715884105727" }
```

### bytes

```lua
types.bytes
```

Bytes. See [Schemas](schemas.md).

```lua
schema({ blob = types.bytes }):check { blob = bytes("hawk") }
```

## What a schema does {#schema}

### check

```lua
schema:check(row)
```

The row converted, or `nil` and a list of problems, each with `field` and `message`. See
[Schemas](schemas.md).

```lua
schema({ qty = types.integer }):check { qty = "many" }
```

## What a store does {#store}

### table

```lua
shop:table(name, schema, { engine =, order =, partition =, rows =, seed =, migrate =, version =, up =, down = }) --> table
```

Declares a table whose rows fit the schema. `{ engine = "columns" }` makes a column
table. See [Stores](stores.md).

```lua
notes = shop:table("notes", schema({ id = types.integer, body = types.text }, { key = "id" }))
notes:insert { id = 1, body = "ring the bank" }
```

### view

```lua
shop:view(name, function() ... end) --> view
```

Declares a view, a named stream that the function makes each time it is read. See
[Stores](stores.md).

```lua
low = shop:view("low_stock", function() return stock:rows():where |qty < 10| end)
low:rows()
```

### transaction

```lua
shop:transaction(function() ... end, { tag =, confirm =, partitions =, tables = })
```

Makes the writes of the function one commit, across tables, and undoes them all if it
fails. See [Stores](stores.md).

```lua
shop:transaction(function()
  stock:update { item = "pen", qty = 119 }
  stock:update { item = "ink", qty = 9 }
end)
stock:rows()
```

### once

```lua
shop:once(name, function() ... end)
```

Calls the function as one transaction unless the store ran `name` before, and gives
whether it ran. See [Stores](stores.md).

```lua
shop:once("more pads", function() stock:update { item = "pad", qty = 50 } end)
```

### upgrade

```lua
shop:upgrade(name)
```

Moves the rows of a table's lowest version into the next, again and again, until only
the newest is left. See [Stores](stores.md).

```lua
shop:upgrade("orders")
```

### repartition

```lua
shop:repartition(n)
```

Changes how many partitions the store's divided tables have, before they are declared.
See [Parts and workers](parts.md).

```lua
shop:repartition(8)
```

### log

```lua
shop:log { from =, to =, tables = } --> stream
```

The log as a stream of changes, one row for each row a commit changed. See
[Stores](stores.md).

```lua
stock:update { item = "pen", qty = 100 }
shop:log { tables = { "stock" } }
```

### lsn

```lua
shop:lsn()
```

The LSN of the last commit. See [Stores](stores.md).

```lua
shop:lsn()
```

### on_commit

```lua
shop:on_commit(function(tx) ... end)
```

Calls the function with each later commit that changes a row, once the write that made
it returns. See [Stores](stores.md).

```lua
shop:on_commit(function(tx)
  for change in tx:changes() do print(change.op, change.key.item) end
end)
stock:update { item = "pen", qty = 100 }
```

### reader

```lua
shop:reader(name) --> reader
```

A named reader of the log, whose position the store keeps. See [Stores](stores.md).

```lua
audit = shop:reader("audit")
audit:follow(function(tx) for change in tx:changes() do print(change.op) end end)
audit:lsn()
```

### positions

```lua
olap:positions()
```

What the followers with `{ into = olap }` have applied, each with the `reader`, the id
of the `store` it follows, the `lsn` of the last transaction it applied and the time
`at` which that was committed. See [Stores](stores.md).

```lua
olap = store()
shop:reader("olap"):follow(function(tx) end, { into = olap, tables = { "stock" } })
olap:positions()
```

### readers

```lua
shop:readers()
```

Each reader, with its `name`, `lsn`, `lag` and whether it is `following` now. See
[Serving](serving.md).

```lua
shop:reader("audit"):follow(function(tx) end)
shop:readers()
```

### schedule

```lua
shop:schedule(name, when, function() ... end, { catch_up = })
```

Runs the function whenever `when` is due: an interval such as `"1d"`, or a cron
expression in UTC. See [Stores](stores.md).

```lua
shop:schedule("restock", "1d", function() stock:update { item = "ink", qty = 50 } end)
```

### archive

```lua
shop:archive()
```

Closes the open segment of the log and archives every segment now. See
[Stores](stores.md).

```lua
shop:archive()
```

### base

```lua
shop:base(dir)
```

Writes every declared table as it is now into a directory, and gives its path. See
[Stores](stores.md).

```lua
shop:base("/backups/shop")
```

### checkpoint

```lua
shop:checkpoint()
```

Writes the changed pages now, so that less of the log is replayed when the store opens.
See [Stores](stores.md).

```lua
shop:checkpoint()
```

### prepare

```lua
shop:prepare(id, function() ... end)
```

Runs the function and keeps what it wrote unseen until `commit()`, also after a crash.
See [Transactions across stores](transactions.md).

```lua
shop:prepare("order-7", function() stock:update { item = "pen", qty = 90 } end)
shop:commit("order-7")
```

### commit

```lua
shop:commit(id)
```

Commits a prepared transaction, and gives whether there was one. See
[Transactions across stores](transactions.md).

```lua
shop:prepare("order-7", function() stock:update { item = "pen", qty = 90 } end)
shop:commit("order-7")
```

### rollback

```lua
shop:rollback(id)
```

Drops a prepared transaction. See [Transactions across stores](transactions.md).

```lua
shop:prepare("order-7", function() stock:update { item = "pen", qty = 90 } end)
shop:rollback("order-7")
```

### prepared

```lua
shop:prepared()
```

The transactions that are prepared, each with its `id`. See
[Transactions across stores](transactions.md).

```lua
shop:prepare("order-7", function() stock:update { item = "pen", qty = 90 } end)
shop:prepared()
```

### status

```lua
shop:status()
```

The store's `role`, `term`, the `lsn` it shows and the last it has `logged`, and on a
mirror its connection. See [Mirrors](mirrors.md).

```lua
shop:status()
```

### mirrors

```lua
shop:mirrors()
```

The mirrors that have connected since the primary started, with what each has applied.
See [Mirrors](mirrors.md).

```lua
shop:mirrors()
```

### promote

```lua
shop:promote { others = { url, ... }, force = true }
```

Makes a mirror the primary, and gives the new term. See [Mirrors](mirrors.md).

```lua
copy:promote { others = { "hawk://primary:7070" } }
```

## What a table does {#table}

### get

```lua
t:get(key)
```

The row with the key, or `nil`. See [Stores](stores.md).

```lua
stock:get("pen")
```

### rows

```lua
t:rows { index = } --> stream
```

A stream of the rows in key order, as they were when it began. See [Stores](stores.md).

```lua
stock:rows():where |qty < 50|
```

### insert

```lua
t:insert(row or { row, ... } or stream)
```

Adds a row, and fails if its key is there. Several are written in one transaction. See
[Stores](stores.md).

```lua
stock:insert { item = "clip", name = "Paper clip", qty = 500 }
```

### upsert

```lua
t:upsert(row or { row, ... } or stream)
```

Adds a row, or replaces the row with its key. See [Stores](stores.md).

```lua
stock:upsert { item = "pen", name = "Ballpoint pen", qty = 80 }
```

### update

```lua
t:update(row) or t:update(filter, changes)
```

Changes the fields a row gives of the row with its key, or every row that passes a
filter. See [Stores](stores.md).

```lua
stock:update { item = "ink", qty = 12 }
stock:update(|qty < 50|, { qty = 50 })
```

### delete

```lua
t:delete(key or filter)
```

Removes the row with the key, or every row that passes a filter. See
[Stores](stores.md).

```lua
stock:delete("pad")
stock:delete(|qty > 100|)
```

### merge

```lua
t:merge(rows, { key =, matched =, unmatched = })
```

Merges a stream or a list of rows into the table, as a stream's `merge()` does, in one
transaction. See [Stores](stores.md).

```lua
stock:merge(from { { item = "pen", name = "Ballpoint pen", qty = 70 }, { item = "nib", name = "Nib", qty = 5 } })
```

### at

```lua
t:at(lsn or time) --> stream
```

The rows as they were after the commits up to an LSN or a time. See [Stores](stores.md).

```lua
before = shop:lsn()
stock:delete("pad")
stock:at(before)
```

### upgrade

```lua
t:upgrade()
```

Moves the rows of this version, the lowest declared, into the next, and drops it. See
[Stores](stores.md).

```lua
shop:table("orders", orders_v1, { version = 1 }):upgrade()
```

## What a column table does {#columns}

### append

```lua
t:append(row or { row, ... } or stream)
```

Adds rows, all or none, and gives how many. In a table with a key, no row may have the
key of one there is. See [Stores](stores.md).

```lua
ticks:append { at = timestamp("2026-03-05T09:00:00Z"), item = "pad", price = 4.1 }
```

### upsert

```lua
t:upsert(row or { row, ... } or stream)
```

In a table with a key, adds rows each in place of the row with its key, all or none, and
gives how many. See [Stores](stores.md).

```lua
facts = shop:table("facts", schema({ id = types.integer, qty = types.integer }, { key = "id" }), { engine = "columns" })
facts:append { { id = 1, qty = 2 }, { id = 2, qty = 5 } }
facts:upsert { id = 1, qty = 3 }
```

### delete

```lua
t:delete(key or { key, ... })
```

In a table with a key, deletes the rows with those keys, and gives how many there were.
See [Stores](stores.md).

```lua
facts = shop:table("facts", schema({ id = types.integer, qty = types.integer }, { key = "id" }), { engine = "columns" })
facts:append { { id = 1, qty = 2 }, { id = 2, qty = 5 } }
facts:delete(2)
```

### rows

```lua
t:rows() --> stream
```

A stream of the rows as they were when it began, in `order`. See [Stores](stores.md).

```lua
ticks:rows():where |item == "pen"|
```

### freeze

```lua
t:freeze()
```

Moves the rows held since the last block into a block. See [Stores](stores.md).

```lua
ticks:freeze()
```

### drop

```lua
t:drop { before = value }
```

Drops the rows whose `order` value is before a value, or every row, and gives how many.
See [Stores](stores.md).

```lua
ticks:drop { before = timestamp("2026-03-03T00:00:00Z") }
```

## What a star does {#star}

### rows

```lua
star:rows({ dimension, ... }) --> stream
```

The fact with the columns of each dimension, named `DIMENSION_COLUMN`, or of the
dimensions listed. A fact whose dimension lacks its row has nulls for that dimension's
columns, and a dimension with history gives the version valid at the fact's `order`. See
[Stores](stores.md).

```lua
lines = shop:table("lines", schema({ id = types.integer, at = types.timestamp, qty = types.integer }, { key = "id" }))
lines:insert { id = 1, at = timestamp("2026-03-02T09:00:00Z"), qty = 3 }
sales = star(store(), {
  name = "sales",
  from = shop,
  fact = { table = "lines", keys = { day = |date(at)| }, measures = { qty = sum("qty") } },
  dimensions = { day = { calendar = { from = "2026-01-01", to = "2026-12-31" } } },
})
sales:rows():select { "day", "day_quarter", "qty" }:write()
```

### query

```lua
star:query { rows = { level, ... }, columns = { level, ... }, measures = { name, ... }, where = { [level] = value } } --> stream
```

The measures of the facts that `where` passes, for each tuple of the levels of `rows`
and then `columns`, as a stream sorted by the levels. A level is a dimension's column,
e.g. `"customer.city"`, or a dimension's name for its key. A fact whose dimension lacks
its row is under the null member. See [Stores](stores.md).

```lua
lines = shop:table("lines", schema({ id = types.integer, at = types.timestamp, qty = types.integer }, { key = "id" }))
lines:insert { { id = 1, at = timestamp("2026-03-02T09:00:00Z"), qty = 3 }, { id = 2, at = timestamp("2026-07-01T09:00:00Z"), qty = 2 } }
sales = star(store(), {
  name = "sales",
  from = shop,
  fact = { table = "lines", keys = { day = |date(at)| }, measures = { qty = sum("qty"), lines = count() } },
  dimensions = { day = { calendar = { from = "2026-01-01", to = "2026-12-31" } } },
})
sales:query { rows = { "day.quarter" }, measures = { "qty", "lines" }, where = { "day.year" = 2026 } }:write()
```

## What a view does {#view}

### rows

```lua
v:rows() --> stream
```

The stream the view's function makes. See [Stores](stores.md).

```lua
shop:view("pens", function() return stock:rows():where |item == "pen"| end):rows()
```

## What a reader does {#reader}

### follow

```lua
reader:follow(function(tx) ... end, { into =, tables =, live =, tries = }) --> follower
```

Gives the function each transaction after the reader's position, then each later
commit. With `into`, each is given once, inside a transaction of that store, which
keeps the position. `tables` then names the tables whose rows are the first
transaction. On a remote store's reader it also takes `live` and `tries`, and gives a
follower. See [Stores](stores.md).

```lua
olap = store()
seen = olap:table("seen", schema({ item = types.text, qty = types.integer }, { key = "item" }))
shop:reader("olap"):follow(function(tx)
  tx:rows { table = "stock" }:where(|sign > 0|):each(function(row) seen:upsert { item = row.item, qty = row.qty } end)
end, { into = olap, tables = { "stock" } })
```

### lsn

```lua
reader:lsn()
```

The LSN the reader has handled. See [Stores](stores.md).

```lua
audit = shop:reader("audit")
audit:follow(function(tx) end)
audit:lsn()
```

### seek

```lua
reader:seek(lsn)
```

Moves the reader's position. See [Stores](stores.md).

```lua
shop:reader("audit"):seek(0)
```

## What a follower does {#follower}

### status

```lua
follower:status()
```

Its `state`, the `lsn` it has handled, its `lag`, its `failures` in a row and the last
`error`. See [Serving](serving.md).

```lua
watcher = remote:reader("audit"):follow(function(tx) end, { tries = 6 })
watcher:status()
```

### stop

```lua
follower:stop()
```

Ends the follower. See [Serving](serving.md).

```lua
watcher = remote:reader("audit"):follow(function(tx) end, { tries = 6 })
watcher:stop()
```

## What a commit has {#commit}

### changes

```lua
tx:changes { table = name }
```

The changes of the commit, each with `table`, `op`, `key`, `before` and `after`, for a
`for` loop. See [Stores](stores.md).

```lua
shop:on_commit(function(tx)
  for change in tx:changes { table = "stock" } do print(change.key.item, change.after.qty) end
end)
stock:update { item = "pen", qty = 100 }
```

### rows

```lua
tx:rows { table = name } --> stream
```

The commit's changes to one table as ledger rows: the table's fields, then `sign`. An
added row has `sign = 1`, a removed row `sign = -1`, and an update gives both. A sum of
`x * sign` over every commit is the sum of `x` over the table. In a store that keeps
its log, a column table's appends are added rows and its deletes removed ones. See
[Stores](stores.md).

```lua
shop:on_commit(function(tx)
  tx:rows { table = "stock" }:each(function(row) print(row.item, row.qty, row.sign) end)
end)
stock:update { item = "pen", qty = 100 }
```

## What archived logs do {#logs}

### describe

```lua
past:describe()
```

What the logs hold, by store, with the gaps between them. See [Stores](stores.md).

```lua
past = logs { "/backups/shop" }
past:describe()
```

### at

```lua
past:at(time) --> logs-at
```

The tables as they were at a time. See [Stores](stores.md).

```lua
past = logs { "/backups/shop" }
past:at("2026-03-01T00:00:00Z"):table("stock")
```

### history

```lua
past:history(name) --> stream
```

Each version of each row of a table, with `valid_from` and `valid_to`. See
[Stores](stores.md).

```lua
past = logs { "/backups/shop" }
past:history("stock"):where |item == "pen"|
```

### log

```lua
past:log { from =, to =, tables = } --> stream
```

The changes, as a store's `log()` gives them. See [Stores](stores.md).

```lua
past = logs { "/backups/shop" }
past:log { from = "2026-03-01", tables = { "stock" } }
```

### needed

```lua
past:needed { from = }
```

The base and segments a replay from a time on needs, and those it does not. See
[Stores](stores.md).

```lua
past = logs { "/backups/shop" }
past:needed { from = "2026-06-01" }
```

## What logs at a time do {#logs-at}

### table

```lua
at:table(name) --> stream
```

A table's rows at that time. See [Stores](stores.md).

```lua
past = logs { "/backups/shop" }
past:at("2026-03-01T00:00:00Z"):table("stock")
```

## Archives {#archive}

### to

```lua
archive.to(dir)
```

A function that copies a segment of the log into a directory, or an S3 url. See
[Stores](stores.md).

```lua
shop = store("shop", { keep = "7d", archive = archive.to("/backups/shop") })
```

### remove

```lua
archive.remove(where)
```

Removes a base or segment that `needed()` named. See [Stores](stores.md).

```lua
past = logs { "/backups/shop" }
for _, where in ipairs(past:needed({ from = "2026-06-01" }).unneeded) do archive.remove(where) end
```

## Serving {#serving}

### serve

```lua
serve(url, { cors =, token = }) --> server
```

Listens at an address: `http://` for HTTP, `hawk://` for other hawks, `postgres://` for
SQL. The program then stays up. See [Serving](serving.md).

```lua
api = serve("http://127.0.0.1:8080")
api:get("/orders", function() return orders end)
```

### every

```lua
every(interval, function() ... end) --> timer
```

Runs the function every interval, such as `"5m"`, while the program stays up. See
[Serving](serving.md).

```lua
every("5m", function() print(stock:get("ink").qty) end)
```

### response

```lua
response { status =, headers =, body = }
```

What a handler returns to set the status and headers of its answer. See
[Serving](serving.md).

```lua
api:get("/teapot", function() return response { status = 418, body = "short and stout" } end)
```

### mcp

```lua
mcp { name = stream, ... }
```

Serves the streams to an AI assistant over standard input and output, by the Model
Context Protocol. See [Serving](serving.md).

```lua
mcp { orders = orders, stock = stock:rows() }
```

### connect

```lua
connect(url, { token =, timeout =, headers =, compress = }) --> remote
```

Connects to another hawk's store at `hawk://`, an HTTP API at `http://` or `https://`, or a
database at `postgres://` or `mysql://`. See [Serving](serving.md).

```lua
remote = connect("hawk://127.0.0.1:7070/shop")
remote:table("stock"):get("pen")
```

## What a server does {#server}

### get

```lua
api:get(path, function(req) ... end) --> server
```

Adds a route for `GET`, whose handler answers with what it returns. `{name}` in the path
matches a segment. See [Serving](serving.md).

```lua
api:get("/orders/{id}", function(req)
  local id = tonumber(req.params.id)
  return orders:where(function(r) return r.id == id end)
end)
```

### post

```lua
api:post(path, function(req) ... end) --> server
```

Adds a route for `POST`. See [Serving](serving.md).

```lua
api:post("/stock", function(req) stock:insert(req:rows()) end)
```

### put

```lua
api:put(path, function(req) ... end) --> server
```

Adds a route for `PUT`. See [Serving](serving.md).

```lua
api:put("/stock/{item}", function(req) stock:upsert(json.decode(req.body)) end)
```

### patch

```lua
api:patch(path, function(req) ... end) --> server
```

Adds a route for `PATCH`. See [Serving](serving.md).

```lua
api:patch("/stock/{item}", function(req) stock:update(json.decode(req.body)) end)
```

### delete

```lua
api:delete(path, function(req) ... end) --> server
```

Adds a route for `DELETE`. See [Serving](serving.md).

```lua
api:delete("/stock/{item}", function(req) stock:delete(req.params.item) end)
```

### crud

```lua
api:crud(path, table, { only = { "get", ... } }) --> server
```

Serves the rows of a store's table or view over HTTP, by key. See [Stores](stores.md).

```lua
api:crud("/stock", stock, { only = { "get" } })
```

### model

```lua
api:model(path, { name = stream, ... }, { timeout =, memory =, limit = }) --> server
```

Lets clients query the streams with hawk, sandboxed and bounded. See
[Serving](serving.md).

```lua
api:model("/data", { orders = orders, stock = stock:rows() }, { timeout = "5s" })
```

### mcp

```lua
api:mcp(path, { name = stream, ... }) --> server
```

Lets an AI assistant query the streams by the Model Context Protocol. See
[Serving](serving.md).

```lua
api:mcp("/mcp", { orders = orders })
```

### xmla

```lua
api:xmla(path, { star, ... }, { catalog = }) --> server
```

Serves the stars as cubes over XMLA, for OLAP clients such as Excel's pivot tables and
Tableau. The key and each column of a dimension are a hierarchy, and the measures are
the cube's. The catalog is `hawk` unless `catalog` names another. See
[Serving](serving.md).

```lua
api:xmla("/xmla", { sales }, { catalog = "shop" })
```

### openapi

```lua
api:openapi(path, { title =, version = }) --> server
```

Serves an OpenAPI document of the server's routes. See [Serving](serving.md).

```lua
api:openapi("/openapi.json", { title = "Shop", version = "1" })
```

### docs

```lua
api:docs(path, { script = }) --> server
```

Serves a page that lists the routes of the OpenAPI document and tries them. See
[Serving](serving.md).

```lua
api:docs("/docs")
```

### console

```lua
api:console(path, { model = }) --> server
```

Serves a page that runs queries of the server's model. See [Serving](serving.md).

```lua
api:console("/console", { model = "/data" })
```

### store

```lua
server:store(name, store, { timeout =, memory = })
```

Offers a store to other hawks, at `hawk://`, or as a database, at `postgres://`. See
[Serving](serving.md).

```lua
serve("hawk://127.0.0.1:7070"):store("shop", shop)
```

### stop

```lua
api:stop()
```

Stops the server and frees its address. See [Serving](serving.md).

```lua
api:stop()
```

## What a request has {#request}

### rows

```lua
req:rows { format =, schema =, ... } --> stream
```

The body read as rows, in the format of its `Content-Type`. `req` also has `method`,
`path`, `params`, `query`, `headers` and `body`. See [Serving](serving.md).

```lua
api:post("/orders", function(req) return req:rows():where |qty > 0| end)
```

## What a timer does {#timer}

### stop

```lua
timer:stop()
```

Ends the timer. See [Serving](serving.md).

```lua
ticker = every("1m", function() print("tick") end)
ticker:stop()
```

## What an HTTP API does {#client}

### get

```lua
api:get(path, { query =, headers =, timeout = })
```

Sends a `GET` request, and gives the response. See [Requests over HTTP](requests.md).

```lua
web = connect("https://api.example.com")
web:get("/orders", { query = { page = 2 } }):rows()
```

### head

```lua
api:head(path, { query =, headers =, timeout = })
```

Sends a `HEAD` request. See [Requests over HTTP](requests.md).

```lua
web:head("/orders").headers["content-length"]
```

### post

```lua
api:post(path, { body =, query =, headers =, timeout = })
```

Sends a `POST` request, whose body is text, a table sent as JSON, or a stream. See
[Requests over HTTP](requests.md).

```lua
web:post("/orders", { body = { id = 7, item = "pad", qty = 1 } })
```

### put

```lua
api:put(path, { body =, query =, headers =, timeout = })
```

Sends a `PUT` request. See [Requests over HTTP](requests.md).

```lua
web:put("/orders/7", { body = { id = 7, item = "pad", qty = 2 } })
```

### patch

```lua
api:patch(path, { body =, query =, headers =, timeout = })
```

Sends a `PATCH` request. See [Requests over HTTP](requests.md).

```lua
web:patch("/orders/7", { body = { qty = 3 } })
```

### delete

```lua
api:delete(path, { query =, headers =, timeout = })
```

Sends a `DELETE` request. See [Requests over HTTP](requests.md).

```lua
web:delete("/orders/7")
```

## What a response has {#response}

### rows

```lua
res:rows { format =, schema =, ... } --> stream
```

The body read as rows, which fails unless `ok` is true. A response also has `status`,
`ok`, `headers`, `body`, `links` and `url`. See [Requests over HTTP](requests.md).

```lua
web:get("/orders"):rows():where |qty > 2|
```

## What a remote store does {#remote}

A remote store is what `connect()` gives for `hawk://`.

### table

```lua
shop:table(name) --> remote-table
```

The server's table. See [Serving](serving.md).

```lua
remote = connect("hawk://127.0.0.1:7070/shop")
remote:table("stock"):get("pen")
```

### run

```lua
shop:run(function(...) ... end, ...)
```

Runs the function on the server as one transaction that only reads, and gives what it
returns. See [Serving](serving.md).

```lua
remote:run(function(item) return stock:get(item) end, "pen")
```

### transaction

```lua
shop:transaction(function(...) ... end, ...)
```

Runs the function on the server as one transaction that may write. See
[Serving](serving.md).

```lua
remote:transaction(function(item, n)
  local row = stock:get(item)
  stock:update { item = item, qty = row.qty - n }
end, "pen", 2)
```

### pipelined

```lua
shop:pipelined() --> remote
```

The store over the same connection, with methods that give replies to come in place of
waiting. See [Serving](serving.md).

```lua
later = remote:pipelined()
for _, item in ipairs { "pen", "ink" } do later:table("stock"):update { item = item, qty = 0 } end
later:wait()
```

### wait

```lua
later:wait()
```

Waits for every reply of a pipelined store, and fails with the first failure. See
[Serving](serving.md).

```lua
later = remote:pipelined()
later:table("stock"):delete("pad")
later:wait()
```

### reader

```lua
shop:reader(name) --> reader
```

A named reader of the server's log, whose position the server keeps. See
[Serving](serving.md).

```lua
remote:reader("audit"):follow(function(tx) print(tx.lsn) end)
```

### status

```lua
shop:status()
```

The server store's `role`, `term` and `lsn`. See [Mirrors](mirrors.md).

```lua
remote:status()
```

### promote

```lua
shop:promote { others = { url, ... }, force = true }
```

Makes the mirror at the address the primary. See [Mirrors](mirrors.md).

```lua
connect("hawk://copy:7070/shop"):promote { others = { "hawk://primary:7070" } }
```

### prepare

```lua
shop:prepare(id, function() ... end)
```

Prepares the function's writes on the server, unseen until `commit()`. See
[Transactions across stores](transactions.md).

```lua
remote:prepare("order-7", function() stock:update { item = "pen", qty = 90 } end)
remote:commit("order-7")
```

### commit

```lua
shop:commit(id)
```

Commits a prepared transaction on the server. See
[Transactions across stores](transactions.md).

```lua
remote:commit("order-7")
```

### rollback

```lua
shop:rollback(id)
```

Drops a prepared transaction on the server. See
[Transactions across stores](transactions.md).

```lua
remote:rollback("order-7")
```

### prepared

```lua
shop:prepared()
```

The transactions prepared on the server. See [Transactions across stores](transactions.md).

```lua
remote:prepared()
```

## What a remote table does {#remote-table}

### get

```lua
t:get(key)
```

The row with the key, or `nil`. See [Serving](serving.md).

```lua
remote:table("stock"):get("pen")
```

### rows

```lua
t:rows() --> stream
```

A stream of the table whose steps run on the server, so that only the rows they give
are sent. See [Serving](serving.md).

```lua
remote:table("stock"):rows():where(|qty < 10|) { "item" }
```

### insert

```lua
t:insert(row or { row, ... } or stream)
```

Adds a row, and fails if its key is there. See [Serving](serving.md).

```lua
remote:table("stock"):insert { item = "clip", name = "Paper clip", qty = 500 }
```

### upsert

```lua
t:upsert(row or { row, ... } or stream)
```

Adds a row, or replaces the row with its key. See [Serving](serving.md).

```lua
remote:table("stock"):upsert { item = "pen", name = "Ballpoint pen", qty = 80 }
```

### update

```lua
t:update(row)
```

Changes the fields a row gives of the row with its key. See [Serving](serving.md).

```lua
remote:table("stock"):update { item = "ink", qty = 12 }
```

### delete

```lua
t:delete(key)
```

Removes the row with the key. See [Serving](serving.md).

```lua
remote:table("stock"):delete("pad")
```

## What a reply to come does {#reply}

### wait

```lua
reply:wait()
```

What the pipelined method gives, once it comes, or its failure. See
[Serving](serving.md).

```lua
pen = remote:pipelined():table("stock"):get("pen")
pen:wait().qty
```

### cancel

```lua
reply:cancel()
```

Asks the server to stop the request. See [Serving](serving.md).

```lua
slow = remote:pipelined():run("return slow_report()")
slow:cancel()
```

## What a database does {#database}

A database is what `connect()` gives for `postgres://` or `mysql://`.

### query

```lua
db:query(sql, ...) --> stream
```

The rows a statement gives, read whole. What follows the statement are its parameters.
See [PostgreSQL and MySQL](databases.md).

```lua
db = connect("postgres://ann@localhost/shop")
db:query("select * from orders where qty > $1", 2)
```

### execute

```lua
db:execute(sql, ...)
```

Runs a statement, and gives how many rows it changed. See
[PostgreSQL and MySQL](databases.md).

```lua
db:execute("update stock set qty = qty - $1 where item = $2", 2, "pen")
```

### transaction

```lua
db:transaction(function() ... end)
```

Commits what the function did if it returns, and rolls it back if it fails. See
[PostgreSQL and MySQL](databases.md).

```lua
db:transaction(function()
  db:execute("insert into orders values ($1, $2)", 7, "pad")
  db:execute("update stock set qty = qty - 1 where item = $1", "pad")
end)
```

### prepare

```lua
db:prepare(id, function() ... end)
```

Prepares what the function writes, to be committed later. See
[Transactions across stores](transactions.md).

```lua
db:prepare("order-7", function() db:execute("delete from holds where id = $1", 7) end)
db:commit("order-7")
```

### commit

```lua
db:commit(id)
```

Commits a prepared transaction. See [Transactions across stores](transactions.md).

```lua
db:commit("order-7")
```

### rollback

```lua
db:rollback(id)
```

Drops a prepared transaction. See [Transactions across stores](transactions.md).

```lua
db:rollback("order-7")
```

### prepared

```lua
db:prepared()
```

The transactions that are prepared. See [Transactions across stores](transactions.md).

```lua
db:prepared()
```

## What a transaction manager does {#manager}

### run

```lua
tm:run(function(tx) ... end)
```

Runs the function as one transaction across the stores, and gives what it returns. See
[Transactions across stores](transactions.md).

```lua
tm:run(function(tx)
  stock:update { item = "pen", qty = 90 }
  tx:with("bank", function() paid:insert { order = 7, amount = 15 } end)
end)
```

### recover

```lua
tm:recover()
```

Finishes what is left of transactions that were decided, and gives what it did. See
[Transactions across stores](transactions.md).

```lua
tm:recover()
```

### pending

```lua
tm:pending()
```

The parts that wait to be committed in a participant that could not be reached. See
[Transactions across stores](transactions.md).

```lua
tm:pending()
```

## What a transaction across stores does {#transaction}

### with

```lua
tx:with(name, function(...) ... end, ...)
```

Prepares what the function writes in a participant, and gives what it returns. See
[Transactions across stores](transactions.md).

```lua
tm:run(function(tx)
  local amount = 15
  tx:with("bank", function() paid:insert { order = 7, amount = amount } end)
end)
```
