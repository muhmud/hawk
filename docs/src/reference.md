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

## Reading and writing {#functions}

### input

```lua
input --> stream
```

The rows of the files on the command line, or of standard input. See [Programs](programs.md).

### source

```lua
source(path, { format =, header =, columns =, separator =, comment =, rows =, table =, query = }) --> stream
```

Opens a file as a stream. Every option is optional, and the format is that of the
file's extension unless `format` names one. See [Sorting, matching and state](flow.md).

### from

```lua
from { { column = value, ... }, ... } --> stream
```

A stream of the rows of a Lua table, each a table of named columns. One table of named
columns is one row. See [Combining and reshaping](combining.md).

### print

```lua
print(...)
```

Writes its values to standard output, separated by tabs, in order with the rows written
there. See [Formats](formats.md).

### exit

```lua
exit(status)
```

Ends the run, once the rows read so far have passed through the program and its
outputs are written. See [Formats](formats.md).

### env

```lua
env.NAME
```

An environment variable, read as a field of text is, or nil when it is not set. See
[Sorting, matching and state](flow.md).

### at

```lua
at.row, at.input_row, at.input
```

The row being processed: its number in its source, its number in its input, and the
name of the input. See [Sorting, matching and state](flow.md).

### null

```lua
null
```

A missing value, where `nil` cannot be written, as in a field of a new table. See
[Sorting, matching and state](flow.md).

### workers

```lua
workers(n)
```

Runs `n` copies of the part it is called first in, up to 256. See
[Parts and workers](parts.md).

## Aggregates {#aggregates}

### count

```lua
count(column) --> aggregate
```

How many rows have a value in the column, or how many rows there are for `count()`. See
[Aggregates and windows](aggregates.md).

### count_distinct

```lua
count_distinct(column) --> aggregate
```

How many different values the column has. See [Combining and reshaping](combining.md).

### sum

```lua
sum(column) --> aggregate
```

The sum of the column's values, or 0 when there are none. See
[Aggregates and windows](aggregates.md).

### avg

```lua
avg(column) --> aggregate
```

The mean of the column's values. See [Aggregates and windows](aggregates.md).

### min

```lua
min(column) --> aggregate
```

The least of the column's values. See [Aggregates and windows](aggregates.md).

### max

```lua
max(column) --> aggregate
```

The greatest of the column's values. See [Aggregates and windows](aggregates.md).

### first

```lua
first(column) --> aggregate
```

The first value of the column in each group. See [Aggregates and windows](aggregates.md).

### last

```lua
last(column) --> aggregate
```

The last value of the column in each group. See [Aggregates and windows](aggregates.md).

### median

```lua
median(column) --> aggregate
```

The middle of the column's values. See [Combining and reshaping](combining.md).

### percentile

```lua
percentile(column, fraction) --> aggregate
```

The value below which that fraction of the column's values fall, as
`percentile("ms", 0.95)`. See [Combining and reshaping](combining.md).

### stddev

```lua
stddev(column) --> aggregate
```

The standard deviation of a sample of the column's values. See
[Combining and reshaping](combining.md).

### variance

```lua
variance(column) --> aggregate
```

The variance of a sample of the column's values. See
[Combining and reshaping](combining.md).

### collect

```lua
collect(column) --> aggregate
```

The column's values as an array. See [Combining and reshaping](combining.md).

### string_agg

```lua
string_agg(column, separator) --> aggregate
```

The column's values as one text, with `separator` between them. See
[Combining and reshaping](combining.md).

### all

```lua
all(column) --> aggregate
```

Whether every value of the column is true. See [Combining and reshaping](combining.md).

### any

```lua
any(column) --> aggregate
```

Whether any value of the column is true. See [Combining and reshaping](combining.md).

## Windows {#windows}

### row_number

```lua
row_number() --> aggregate
```

The row's place in its window, from 1. See [Aggregates and windows](aggregates.md).

### rank

```lua
rank() --> aggregate
```

The row's place in the `order` of its window, shared by equal rows, with places skipped
after them. See [Aggregates and windows](aggregates.md).

### dense_rank

```lua
dense_rank() --> aggregate
```

The row's place in the `order` of its window, shared by equal rows, with no places
skipped. See [Aggregates and windows](aggregates.md).

### percent_rank

```lua
percent_rank() --> aggregate
```

The row's rank as a fraction of its window. See [Aggregates and windows](aggregates.md).

### cume_dist

```lua
cume_dist() --> aggregate
```

The fraction of its window's rows that come at or before the row. See
[Aggregates and windows](aggregates.md).

### ntile

```lua
ntile(n) --> aggregate
```

Which of `n` equal parts of its window the row is in. See
[Aggregates and windows](aggregates.md).

### lag

```lua
lag(column, n, default) --> aggregate
```

The value of the column `n` rows before, 1 unless given, or `default` where there is no
such row. See [Aggregates and windows](aggregates.md).

### lead

```lua
lead(column, n, default) --> aggregate
```

The value of the column `n` rows after, 1 unless given, or `default` where there is no
such row. See [Aggregates and windows](aggregates.md).

### first_value

```lua
first_value(column) --> aggregate
```

The value of the column in the first row of the frame. See
[Aggregates and windows](aggregates.md).

### last_value

```lua
last_value(column) --> aggregate
```

The value of the column in the last row of the frame. See
[Aggregates and windows](aggregates.md).

### nth_value

```lua
nth_value(column, n) --> aggregate
```

The value of the column in the `n`th row of the frame, counted from its end when `n` is
negative. See [Aggregates and windows](aggregates.md).

### unbounded

```lua
unbounded
```

A frame that reaches the end of its window, as `preceding = unbounded`. See
[Aggregates and windows](aggregates.md).

## What an aggregate does {#aggregate}

### window

```lua
a:window { by =, order =, preceding =, following =, unit =, exclude =, ignore_nulls = } --> aggregate
```

Works the aggregate out for each row from the rows around it, so a `select` gives a row
for each row. See [Aggregates and windows](aggregates.md).

### over

```lua
a:over(column, ...) --> aggregate
```

Gives each row the aggregate of every row with the same values in those columns, or of
every row. See [Aggregates and windows](aggregates.md).

### where

```lua
a:where(condition) --> aggregate
```

Takes in only the rows that pass the condition, as SQL's `FILTER (WHERE ...)`. See
[Aggregates and windows](aggregates.md).

### filter

```lua
a:filter(condition) --> aggregate
```

Another name for `where`. See [Aggregates and windows](aggregates.md).

### as

```lua
a:as(template) --> aggregate
```

Names the columns an aggregate of a `matching` pattern gives: `{}` is the name of each.
See [Programs](programs.md).

## Columns {#columns-of-a-step}

### desc

```lua
desc(column)
```

Sorts by the column from high to low. See [Sorting, matching and state](flow.md).

### nulls_first

```lua
nulls_first(column)
```

Sorts the missing values of the column first. See [Sorting, matching and state](flow.md).

### matching

```lua
matching(pattern) --> pattern
```

Every column whose name matches a regular expression, or every column when none is
given, wherever a step lists columns. See [Programs](programs.md).

### cast

```lua
cast(column, type, ...)
```

The column converted to a type, as `cast("id", uuid)`, with what follows the type given
to it. See [Types](types.md).

### bucket

```lua
bucket(column, size)
```

The start of the span of time, of length `size`, that the column's value falls in. See
[Types](types.md).

## What a pattern does {#pattern}

### as

```lua
p:as(template) --> pattern
```

Names the columns the pattern chooses: `{}` is the name and `{1}` the first group of the
pattern. See [Programs](programs.md).

## Values {#values}

### decimal

```lua
decimal(value)
```

An exact number of any size. See [Types](types.md).

### int128

```lua
int128(value)
```

A whole number of up to 128 bits. See [Types](types.md).

### money

```lua
money(amount, currency, places, rounding)
```

A decimal in a currency, rounded to `places` when they are given. See [Types](types.md).

### uuid

```lua
uuid(value)
```

A UUID. See [Types](types.md).

### ip

```lua
ip(value)
```

An IPv4 or IPv6 address, or a network such as `10.0.0.0/8`. See [Types](types.md).

### bytes

```lua
bytes(value)
```

The bytes of a text, written as hex. See [Types](types.md).

### timestamp

```lua
timestamp(value, format, zone)
```

A moment, the same everywhere, read as ISO 8601 unless a `strptime` format is given. See
[Types](types.md).

### datetime

```lua
datetime(value, format, zone)
```

A date and time with no zone, or the clock in a zone at a timestamp. See
[Types](types.md).

### date

```lua
date(value, format, zone)
```

A date, or the date in a zone at a timestamp. See [Types](types.md).

### time

```lua
time(value, format, zone)
```

A time of day. See [Types](types.md).

### duration

```lua
duration(value)
```

A length of time, as `"1h 30m"` or a number of seconds. See [Types](types.md).

### days

```lua
days(n)
```

A duration of `n` days of 24 hours. See [Types](types.md).

### hours

```lua
hours(n)
```

A duration of `n` hours. See [Types](types.md).

### minutes

```lua
minutes(n)
```

A duration of `n` minutes. See [Types](types.md).

### seconds

```lua
seconds(n)
```

A duration of `n` seconds. See [Types](types.md).

### enum

```lua
enum { label, ... }
```

A type whose values are the labels, ordered by their place in the list. See
[Types](types.md).

### format

```lua
format(value, style, places)
```

The text of a value in a chosen form, as a `strftime` pattern for a date. See
[Types](types.md).

## What a value has {#value}

### kind

```lua
v.kind
```

The name of the value's type, as `decimal` or `date`. See [Numbers](numbers.md).

### amount

```lua
m.amount
```

The amount of money, as a decimal. See [Types](types.md).

### currency

```lua
m.currency
```

The currency of money. See [Types](types.md).

### places

```lua
m.places
```

The decimal places money is kept to, if it has any. See [Types](types.md).

### within

```lua
a:within(network)
```

Whether an IP address is in a network, as `ip(addr):within("10.0.0.0/8")`. See
[Types](types.md).

### prefix

```lua
n.prefix
```

The length of an IP network's prefix. See [Types](types.md).

### year

```lua
t.year, t.month, t.day, t.weekday
```

The parts of a date, where weekday 1 is Monday. See [Types](types.md).

### hour

```lua
t.hour, t.minute, t.second
```

The parts of a time. See [Types](types.md).

### unix

```lua
t.unix
```

A timestamp's seconds since 1970. See [Types](types.md).

### seconds

```lua
d.seconds
```

The length of a duration in seconds. See [Types](types.md).

## Text {#text}

### like

```lua
like(text, pattern)
```

Whether text matches a SQL `LIKE` pattern, where `%` is any text and `_` any character.
See [Combining and reshaping](combining.md).

### matches

```lua
matches(text, pattern)
```

Whether text matches a regular expression. See [Combining and reshaping](combining.md).

### capture

```lua
capture(text, pattern)
```

The groups of the first find of a regular expression. See
[Combining and reshaping](combining.md).

### scan

```lua
scan(text, pattern)
```

Every find of a regular expression, as an array. See [Combining and reshaping](combining.md).

### split

```lua
split(text, pattern)
```

The parts of text between the finds of a regular expression. See
[Combining and reshaping](combining.md).

### replace

```lua
replace(text, pattern, with)
```

Text with each find of a regular expression replaced, where `$1` is the first group. See
[Combining and reshaping](combining.md).

## Nested values {#nested}

### array

```lua
array { value, ... }
```

A table marked as an array, so that it is written as one; `array()` is a new empty one.
A plain `{}` is written as an object. See [Formats](formats.md).

### get

```lua
get(value, path)
```

The value at a path, as `get(v, "a.b[2]")`, or nil. `[-1]` is the last item. See
[Formats](formats.md).

### set

```lua
set(value, path, x)
```

The value with `x` at the path, making the objects missing on the way. See
[Formats](formats.md).

### del

```lua
del(value, path)
```

The value with what is at the path removed. See [Formats](formats.md).

### has

```lua
has(row, field)
```

Whether a row or a table has a field, null or not. See [Formats](formats.md).

### walk

```lua
walk(value, function)
```

A copy of a value with the function applied to every value inside, innermost first, and
then to the whole. See [Formats](formats.md).

### paths

```lua
paths(value)
```

The path of every value inside a value, as `{ "a", "a.b", "a.b[1]" }`. See
[Formats](formats.md).

### keys

```lua
keys(value)
```

The keys of a value, as an array. See [Formats](formats.md).

### values

```lua
values(value)
```

The values of a value, as an array. See [Formats](formats.md).

### entries

```lua
entries(value)
```

The fields of a value, as an array of `{ key =, value = }`. See [Formats](formats.md).

### object

```lua
object(list)
```

The object made from an array of `{ key =, value = }`, as `entries()` gives. See
[Formats](formats.md).

## JSON {#json}

### decode

```lua
json.decode(text)
```

The value that JSON text holds. See [Formats](formats.md).

### encode

```lua
json.encode(value, pretty)
```

The JSON text of a value, on one line, or indented when `pretty` is true. See [Formats](formats.md).

## Lists {#list}

### concat

```lua
list.concat(a, b, ...)
```

One array of the items of several. See [Formats](formats.md).

### contains

```lua
list.contains(items, value)
```

Whether an array holds a value. See [Formats](formats.md).

### filter

```lua
list.filter(items, function)
```

An array of the items the function accepts. See [Formats](formats.md).

### flatten

```lua
list.flatten(items, depth)
```

The items of the arrays inside, at every depth or down to `depth`. See [Formats](formats.md).

### index

```lua
list.index(items, value)
```

Where an item is in an array, or nil. See [Formats](formats.md).

### map

```lua
list.map(items, function)
```

An array of what the function gives for each item. See [Formats](formats.md).

### reverse

```lua
list.reverse(items)
```

A copy of an array, reversed. See [Formats](formats.md).

### slice

```lua
list.slice(items, from, to)
```

The items from one position to another, as `list.slice(a, 2, -1)`. See [Formats](formats.md).

### sort

```lua
list.sort(items)
```

A sorted copy of an array. See [Formats](formats.md).

### sum

```lua
list.sum(items)
```

The total of the items. See [Formats](formats.md).

### unique

```lua
list.unique(items)
```

A copy of an array without repeats. See [Formats](formats.md).

## Objects {#object}

### merge

```lua
object.merge(a, b, ...)
```

A new object in which later arguments win, and objects under the same key are merged.
See [Formats](formats.md).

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

### filter

```lua
s:filter(condition) --> stream
```

Another name for `where`. See [Programs](programs.md).

### select

```lua
s:select { column, name = expression, matching "regex", ... } --> stream
```

The columns listed, renamed or computed, in the order written. With an aggregate among
them it gives a row for each group. See [Programs](programs.md).

### update

```lua
s:update { name = expression, ... } --> stream
```

Every column of the row, with the ones in the table added or replaced. A function
changes a copy of the row. See [Programs](programs.md).

### drop

```lua
s:drop { column, ... } --> stream
```

Every column but the ones listed, by name or position. See [Programs](programs.md).

### map

```lua
s:map(function(r, state, emit) ... end) --> stream
```

`update` with a function that may also return `false` to drop the row, and give
`emit` rows to add. See [Programs](programs.md).

### insert

```lua
s:insert({ row, ... } or stream or function(r, state, emit) ... end) --> stream
```

The rows with more added: rows of a table, a stream's, or what a function gives for each
row. See [Programs](programs.md).

### merge

```lua
s:merge(other, { key = column, matched = true, unmatched = true }) --> stream
```

The rows, each changed by the rows of `other` with its key, then the rows of `other`
whose keys it lacks. See [Programs](programs.md).

### each

```lua
s:each(function(r, state) ... end)
```

Runs the stream now, and calls the function with each row. See [Programs](programs.md).

### format

```lua
s:format(template, column, ...) --> stream
```

Each row as one value of text, by a `string.format()` template or one that names
columns in braces. See [Programs](programs.md).

### sort

```lua
s:sort { column, desc "column", nulls_first "column", ... } --> stream
```

The rows ordered by the listed columns. See [Sorting, matching and state](flow.md).

### head

```lua
s:head(n) --> stream
```

The first `n` rows, and the input is read no further than they need. See
[Sorting, matching and state](flow.md).

### tail

```lua
s:tail(n) --> stream
```

The last `n` rows. See [Combining and reshaping](combining.md).

### skip

```lua
s:skip(n) --> stream
```

Every row but the first `n`. See [Combining and reshaping](combining.md).

### sample

```lua
s:sample(n or fraction, seed) --> stream
```

That many rows chosen at random, or each row with that probability. A seed gives the
same rows each run. See [Combining and reshaping](combining.md).

### distinct

```lua
s:distinct({ column, ... }) --> stream
```

The rows without repeats, or the first row for each value of the columns given. See
[Sorting, matching and state](flow.md).

### reduce

```lua
s:reduce(initial, |total, r => ...|) --> stream
```

One value worked out from every row, from `initial` on. See
[Sorting, matching and state](flow.md).

### match

```lua
s:match(condition) action ... --> stream
```

Each row given to the first rule it passes, where a rule is a condition followed by a
`select` table or a function. See [Sorting, matching and state](flow.md).

### match_all

```lua
s:match_all(condition) action ... --> stream
```

`match`, where a row goes to every rule it passes. See
[Sorting, matching and state](flow.md).

### between

```lua
s:between(start, finish) --> stream
```

The rows from one that meets the first condition to the next that meets the second,
both included, as awk's `/start/,/stop/`. See [Sorting, matching and state](flow.md).

### stop

```lua
s:stop(condition) --> stream
```

Drops the rest of an input from the first row that passes the condition. See
[Sorting, matching and state](flow.md).

### begin

```lua
s:begin(function(columns) ... end) --> stream
```

Runs before the first row, and what it returns is the state that later steps are
given. See [Sorting, matching and state](flow.md).

### finish

```lua
s:finish(function(state, emit) ... end) --> stream
```

Runs after the last row, and adds the rows it gives `emit`. See
[Sorting, matching and state](flow.md).

### expect

```lua
s:expect { column, ... } --> stream
```

States the columns of the stream, and fails on a row with others. See
[Sorting, matching and state](flow.md).

### schema

```lua
s:schema(schema) --> stream
```

The rows converted to fit a schema, which fails with the problems of those that do not.
See [Schemas](schemas.md).

### join

```lua
s:join(other, column or { left =, right =, kind = "left", suffix = }) --> stream
```

Pairs the rows of two streams that are equal in a column, or in a list of them. See
[Combining and reshaping](combining.md).

### concat

```lua
s:concat(other) --> stream
```

The rows of the stream, then those of `other`. See [Combining and reshaping](combining.md).

### union

```lua
s:union(other) --> stream
```

The rows of either stream, once each. See [Combining and reshaping](combining.md).

### intersect

```lua
s:intersect(other) --> stream
```

The rows both streams have. See [Combining and reshaping](combining.md).

### except

```lua
s:except(other) --> stream
```

The rows of the stream that `other` does not have. See
[Combining and reshaping](combining.md).

### summarize

```lua
s:summarize({ statistic, ... }) --> stream
```

A row for each column, holding statistics of its values, such as its type, nulls and
median. See [Combining and reshaping](combining.md).

### rollup

```lua
s:rollup() --> stream
```

After a `select` with aggregates, adds subtotals for each leading part of its keys. See
[Combining and reshaping](combining.md).

### cube

```lua
s:cube() --> stream
```

After a `select` with aggregates, adds subtotals for every set of its keys. See
[Combining and reshaping](combining.md).

### grouping_sets

```lua
s:grouping_sets { { column, ... }, ... } --> stream
```

After a `select` with aggregates, adds subtotals for the sets of keys listed. See
[Combining and reshaping](combining.md).

### pivot

```lua
s:pivot { column, on = column, value = aggregate, columns = { ... } } --> stream
```

Turns the values of one column into columns. See [Combining and reshaping](combining.md).

### unpivot

```lua
s:unpivot { column, ..., name = column, value = column } --> stream
```

Turns columns into rows of a name and a value. See [Combining and reshaping](combining.md).

### unnest

```lua
s:unnest(column, { keep_empty = true }) --> stream
```

A row for each item of an array column. See [Combining and reshaping](combining.md).

### snapshot

```lua
s:snapshot() --> stream
```

Reads the stream once, at its first use, and holds its rows for later ones. See
[The REPL](repl.md).

### threads

```lua
s:threads(n) --> stream
```

How many threads read the stream's Parquet or CSV source. See [Formats](formats.md).

### explain

```lua
s:explain()
```

How a read of a store's table finds its rows: by its key, by an index, or by reading
every row. See [Stores](stores.md).

### write

```lua
s:write(path, { format =, header =, separator =, style =, pretty = })
```

Writes the stream to a file once the program ends, or to standard output with no path.
`{column}` in the path sends each row to the file it names. See
[Sorting, matching and state](flow.md).

## Stores {#store-functions}

### store

```lua
store(dir, { keep =, segment =, checkpoint =, sync =, read_only =, archive =, bases =, mirrors = }) --> store
```

Opens the store in a directory, making it if there is none. `store()` is one that lasts
as long as the program. See [Stores](stores.md).

### schema

```lua
schema({ field = type, ... }, { key =, unique =, index =, check =, strict =, description = }) --> schema
```

The fields a row has and the type of each, which converts rows and fails on those that
do not fit. See [Schemas](schemas.md).

### types

```lua
types.integer, types.text, types.optional(t), ...
```

The types of a schema's fields. See [Schemas](schemas.md).

### mirror

```lua
mirror(url, dir, { name =, token =, live =, replace = }) --> store
```

A copy of a store that another hawk serves, kept up to date. It refuses writes. See
[Mirrors](mirrors.md).

### logs

```lua
logs(sources, store) --> logs
```

Reads archived segments of a store's log, without the store. See [Stores](stores.md).

### transactions

```lua
transactions(store, { name = participant, ... }) --> manager
```

Makes one transaction of writes to several stores, which commits everywhere or nowhere.
See [Transactions across stores](transactions.md).

## Types {#types}

### integer

```lua
types.integer { min =, max =, default =, serial =, check =, generated = }
```

A whole number. Calling a type with options narrows it. See [Schemas](schemas.md).

### number

```lua
types.number
```

A number. See [Schemas](schemas.md).

### text

```lua
types.text { min =, max =, matches = }
```

Text, where `min` and `max` bound its length. See [Schemas](schemas.md).

### boolean

```lua
types.boolean
```

True or false. See [Schemas](schemas.md).

### any

```lua
types.any
```

Any value. See [Schemas](schemas.md).

### optional

```lua
types.optional(type)
```

A field that may be missing or null. See [Schemas](schemas.md).

### enum

```lua
types.enum { label, ... }
```

One of the labels. See [Schemas](schemas.md).

### list

```lua
types.list(type)
```

A list of values of a type. See [Schemas](schemas.md).

### decimal

```lua
types.decimal { places = }
```

An exact number, rounded to `places` when they are given. See [Schemas](schemas.md).

### money

```lua
types.money
```

A decimal in a currency. See [Schemas](schemas.md).

### date

```lua
types.date
```

A date. See [Schemas](schemas.md).

### time

```lua
types.time
```

A time of day. See [Schemas](schemas.md).

### datetime

```lua
types.datetime
```

A date and time with no zone. See [Schemas](schemas.md).

### timestamp

```lua
types.timestamp
```

A moment, the same everywhere. See [Schemas](schemas.md).

### duration

```lua
types.duration
```

A length of time. See [Schemas](schemas.md).

### uuid

```lua
types.uuid
```

A UUID. See [Schemas](schemas.md).

### ip

```lua
types.ip
```

An IP address or network. See [Schemas](schemas.md).

### int128

```lua
types.int128
```

A whole number of up to 128 bits. See [Schemas](schemas.md).

### bytes

```lua
types.bytes
```

Bytes. See [Schemas](schemas.md).

## What a schema does {#schema}

### check

```lua
schema:check(row)
```

The row converted, or `nil` and a list of problems, each with `field` and `message`. See
[Schemas](schemas.md).

## What a store does {#store}

### table

```lua
shop:table(name, schema, { engine =, order =, partition =, rows =, seed =, migrate =, version =, up =, down = }) --> table
```

Declares a table whose rows fit the schema. `{ engine = "columns" }` makes a column
table. See [Stores](stores.md).

### view

```lua
shop:view(name, function() ... end) --> view
```

Declares a view, a named stream that the function makes each time it is read. See
[Stores](stores.md).

### transaction

```lua
shop:transaction(function() ... end, { tag =, confirm =, partitions =, tables = })
```

Makes the writes of the function one commit, across tables, and undoes them all if it
fails. See [Stores](stores.md).

### once

```lua
shop:once(name, function() ... end)
```

Calls the function as one transaction unless the store ran `name` before, and gives
whether it ran. See [Stores](stores.md).

### upgrade

```lua
shop:upgrade(name)
```

Moves the rows of a table's lowest version into the next, again and again, until only
the newest is left. See [Stores](stores.md).

### repartition

```lua
shop:repartition(n)
```

Changes how many partitions the store's divided tables have, before they are declared.
See [Parts and workers](parts.md).

### log

```lua
shop:log { from =, to =, tables = } --> stream
```

The log as a stream of changes, one row for each row a commit changed. See
[Stores](stores.md).

### lsn

```lua
shop:lsn()
```

The LSN of the last commit. See [Stores](stores.md).

### on_commit

```lua
shop:on_commit(function(tx) ... end)
```

Calls the function with each later commit that changes a row, once the write that made
it returns. See [Stores](stores.md).

### reader

```lua
shop:reader(name) --> reader
```

A named reader of the log, whose position the store keeps. See [Stores](stores.md).

### readers

```lua
shop:readers()
```

Each reader, with its `name`, `lsn`, `lag` and whether it is `following` now. See
[Serving](serving.md).

### schedule

```lua
shop:schedule(name, when, function() ... end, { catch_up = })
```

Runs the function whenever `when` is due: an interval such as `"1d"`, or a cron
expression in UTC. See [Stores](stores.md).

### archive

```lua
shop:archive()
```

Closes the open segment of the log and archives every segment now. See
[Stores](stores.md).

### base

```lua
shop:base(dir)
```

Writes every declared table as it is now into a directory, and gives its path. See
[Stores](stores.md).

### checkpoint

```lua
shop:checkpoint()
```

Writes the changed pages now, so that less of the log is replayed when the store opens.
See [Stores](stores.md).

### prepare

```lua
shop:prepare(id, function() ... end)
```

Runs the function and keeps what it wrote unseen until `commit()`, also after a crash.
See [Transactions across stores](transactions.md).

### commit

```lua
shop:commit(id)
```

Commits a prepared transaction, and gives whether there was one. See
[Transactions across stores](transactions.md).

### rollback

```lua
shop:rollback(id)
```

Drops a prepared transaction. See [Transactions across stores](transactions.md).

### prepared

```lua
shop:prepared()
```

The transactions that are prepared, each with its `id`. See
[Transactions across stores](transactions.md).

### status

```lua
shop:status()
```

The store's `role`, `term`, the `lsn` it shows and the last it has `logged`, and on a
mirror its connection. See [Mirrors](mirrors.md).

### mirrors

```lua
shop:mirrors()
```

The mirrors that have connected since the primary started, with what each has applied.
See [Mirrors](mirrors.md).

### promote

```lua
shop:promote { others = { url, ... }, force = true }
```

Makes a mirror the primary, and gives the new term. See [Mirrors](mirrors.md).

## What a table does {#table}

### get

```lua
t:get(key)
```

The row with the key, or `nil`. See [Stores](stores.md).

### rows

```lua
t:rows { index = } --> stream
```

A stream of the rows in key order, as they were when it began. See [Stores](stores.md).

### insert

```lua
t:insert(row or { row, ... } or stream)
```

Adds a row, and fails if its key is there. Several are written in one transaction. See
[Stores](stores.md).

### upsert

```lua
t:upsert(row or { row, ... } or stream)
```

Adds a row, or replaces the row with its key. See [Stores](stores.md).

### update

```lua
t:update(row) or t:update(filter, changes)
```

Changes the fields a row gives of the row with its key, or every row that passes a
filter. See [Stores](stores.md).

### delete

```lua
t:delete(key or filter)
```

Removes the row with the key, or every row that passes a filter. See
[Stores](stores.md).

### merge

```lua
t:merge(rows, { key =, matched =, unmatched = })
```

Merges a stream or a list of rows into the table, as a stream's `merge()` does, in one
transaction. See [Stores](stores.md).

### at

```lua
t:at(lsn or time) --> stream
```

The rows as they were after the commits up to an LSN or a time. See [Stores](stores.md).

### upgrade

```lua
t:upgrade()
```

Moves the rows of this version, the lowest declared, into the next, and drops it. See
[Stores](stores.md).

## What a column table does {#columns}

### append

```lua
t:append(row or { row, ... } or stream)
```

Adds rows, all or none, and gives how many. See [Stores](stores.md).

### rows

```lua
t:rows() --> stream
```

A stream of the rows as they were when it began, in `order`. See [Stores](stores.md).

### freeze

```lua
t:freeze()
```

Moves the rows held since the last block into a block. See [Stores](stores.md).

### drop

```lua
t:drop { before = value }
```

Drops the rows whose `order` value is before a value, or every row, and gives how many.
See [Stores](stores.md).

## What a view does {#view}

### rows

```lua
v:rows() --> stream
```

The stream the view's function makes. See [Stores](stores.md).

## What a reader does {#reader}

### follow

```lua
reader:follow(function(tx) ... end, { live =, tries = }) --> follower
```

Gives the function each transaction after the reader's position, then each later
commit. See [Stores](stores.md).

### lsn

```lua
reader:lsn()
```

The LSN the reader has handled. See [Stores](stores.md).

### seek

```lua
reader:seek(lsn)
```

Moves the reader's position. See [Stores](stores.md).

## What a follower does {#follower}

### status

```lua
follower:status()
```

Its `state`, the `lsn` it has handled, its `lag`, its `failures` in a row and the last
`error`. See [Serving](serving.md).

### stop

```lua
follower:stop()
```

Ends the follower. See [Serving](serving.md).

## What a commit has {#commit}

### changes

```lua
tx:changes { table = name }
```

The changes of the commit, each with `table`, `op`, `key`, `before` and `after`, for a
`for` loop. See [Stores](stores.md).

## What archived logs do {#logs}

### describe

```lua
past:describe()
```

What the logs hold, by store, with the gaps between them. See [Stores](stores.md).

### at

```lua
past:at(time) --> logs-at
```

The tables as they were at a time. See [Stores](stores.md).

### history

```lua
past:history(name) --> stream
```

Each version of each row of a table, with `valid_from` and `valid_to`. See
[Stores](stores.md).

### log

```lua
past:log { from =, to =, tables = } --> stream
```

The changes, as a store's `log()` gives them. See [Stores](stores.md).

### needed

```lua
past:needed { from = }
```

The base and segments a replay from a time on needs, and those it does not. See
[Stores](stores.md).

## What logs at a time do {#logs-at}

### table

```lua
at:table(name) --> stream
```

A table's rows at that time. See [Stores](stores.md).

## Archives {#archive}

### to

```lua
archive.to(dir)
```

A function that copies a segment of the log into a directory, or an S3 url. See
[Stores](stores.md).

### remove

```lua
archive.remove(where)
```

Removes a base or segment that `needed()` named. See [Stores](stores.md).

## Serving {#serving}

### serve

```lua
serve(url, { cors =, token = }) --> server
```

Listens at an address: `http://` for HTTP, `hawk://` for other hawks, `postgres://` for
SQL. The program then stays up. See [Serving](serving.md).

### every

```lua
every(interval, function() ... end) --> timer
```

Runs the function every interval, such as `"5m"`, while the program stays up. See
[Serving](serving.md).

### response

```lua
response { status =, headers =, body = }
```

What a handler returns to set the status and headers of its answer. See
[Serving](serving.md).

### mcp

```lua
mcp { name = stream, ... }
```

Serves the streams to an AI assistant over standard input and output, by the Model
Context Protocol. See [Serving](serving.md).

### connect

```lua
connect(url, { token =, timeout =, headers =, compress = }) --> remote
```

Connects to another hawk's store at `hawk://`, an HTTP API at `http://` or `https://`, or a
database at `postgres://` or `mysql://`. See [Serving](serving.md).

## What a server does {#server}

### get

```lua
api:get(path, function(req) ... end) --> server
```

Adds a route for `GET`, whose handler answers with what it returns. `{name}` in the path
matches a segment. See [Serving](serving.md).

### post

```lua
api:post(path, function(req) ... end) --> server
```

Adds a route for `POST`. See [Serving](serving.md).

### put

```lua
api:put(path, function(req) ... end) --> server
```

Adds a route for `PUT`. See [Serving](serving.md).

### patch

```lua
api:patch(path, function(req) ... end) --> server
```

Adds a route for `PATCH`. See [Serving](serving.md).

### delete

```lua
api:delete(path, function(req) ... end) --> server
```

Adds a route for `DELETE`. See [Serving](serving.md).

### crud

```lua
api:crud(path, table, { only = { "get", ... } }) --> server
```

Serves the rows of a store's table or view over HTTP, by key. See [Stores](stores.md).

### model

```lua
api:model(path, { name = stream, ... }, { timeout =, memory =, limit = }) --> server
```

Lets clients query the streams with hawk, sandboxed and bounded. See
[Serving](serving.md).

### mcp

```lua
api:mcp(path, { name = stream, ... }) --> server
```

Lets an AI assistant query the streams by the Model Context Protocol. See
[Serving](serving.md).

### openapi

```lua
api:openapi(path, { title =, version = }) --> server
```

Serves an OpenAPI document of the server's routes. See [Serving](serving.md).

### docs

```lua
api:docs(path, { script = }) --> server
```

Serves a page that lists the routes of the OpenAPI document and tries them. See
[Serving](serving.md).

### console

```lua
api:console(path, { model = }) --> server
```

Serves a page that runs queries of the server's model. See [Serving](serving.md).

### store

```lua
server:store(name, store, { timeout =, memory = })
```

Offers a store to other hawks, at `hawk://`, or as a database, at `postgres://`. See
[Serving](serving.md).

### stop

```lua
api:stop()
```

Stops the server and frees its address. See [Serving](serving.md).

## What a request has {#request}

### rows

```lua
req:rows { format =, schema =, ... } --> stream
```

The body read as rows, in the format of its `Content-Type`. `req` also has `method`,
`path`, `params`, `query`, `headers` and `body`. See [Serving](serving.md).

## What a timer does {#timer}

### stop

```lua
timer:stop()
```

Ends the timer. See [Serving](serving.md).

## What an HTTP API does {#client}

### get

```lua
api:get(path, { query =, headers =, timeout = })
```

Sends a `GET` request, and gives the response. See [Requests over HTTP](requests.md).

### head

```lua
api:head(path, { query =, headers =, timeout = })
```

Sends a `HEAD` request. See [Requests over HTTP](requests.md).

### post

```lua
api:post(path, { body =, query =, headers =, timeout = })
```

Sends a `POST` request, whose body is text, a table sent as JSON, or a stream. See
[Requests over HTTP](requests.md).

### put

```lua
api:put(path, { body =, query =, headers =, timeout = })
```

Sends a `PUT` request. See [Requests over HTTP](requests.md).

### patch

```lua
api:patch(path, { body =, query =, headers =, timeout = })
```

Sends a `PATCH` request. See [Requests over HTTP](requests.md).

### delete

```lua
api:delete(path, { query =, headers =, timeout = })
```

Sends a `DELETE` request. See [Requests over HTTP](requests.md).

## What a response has {#response}

### rows

```lua
res:rows { format =, schema =, ... } --> stream
```

The body read as rows, which fails unless `ok` is true. A response also has `status`,
`ok`, `headers`, `body`, `links` and `url`. See [Requests over HTTP](requests.md).

## What a remote store does {#remote}

A remote store is what `connect()` gives for `hawk://`.

### table

```lua
shop:table(name) --> remote-table
```

The server's table. See [Serving](serving.md).

### run

```lua
shop:run(function(...) ... end, ...)
```

Runs the function on the server as one transaction that only reads, and gives what it
returns. See [Serving](serving.md).

### transaction

```lua
shop:transaction(function(...) ... end, ...)
```

Runs the function on the server as one transaction that may write. See
[Serving](serving.md).

### pipelined

```lua
shop:pipelined() --> remote
```

The store over the same connection, with methods that give replies to come in place of
waiting. See [Serving](serving.md).

### wait

```lua
later:wait()
```

Waits for every reply of a pipelined store, and fails with the first failure. See
[Serving](serving.md).

### reader

```lua
shop:reader(name) --> reader
```

A named reader of the server's log, whose position the server keeps. See
[Serving](serving.md).

### status

```lua
shop:status()
```

The server store's `role`, `term` and `lsn`. See [Mirrors](mirrors.md).

### promote

```lua
shop:promote { others = { url, ... }, force = true }
```

Makes the mirror at the address the primary. See [Mirrors](mirrors.md).

### prepare

```lua
shop:prepare(id, function() ... end)
```

Prepares the function's writes on the server, unseen until `commit()`. See
[Transactions across stores](transactions.md).

### commit

```lua
shop:commit(id)
```

Commits a prepared transaction on the server. See
[Transactions across stores](transactions.md).

### rollback

```lua
shop:rollback(id)
```

Drops a prepared transaction on the server. See
[Transactions across stores](transactions.md).

### prepared

```lua
shop:prepared()
```

The transactions prepared on the server. See [Transactions across stores](transactions.md).

## What a remote table does {#remote-table}

### get

```lua
t:get(key)
```

The row with the key, or `nil`. See [Serving](serving.md).

### rows

```lua
t:rows() --> stream
```

A stream of the table whose steps run on the server, so that only the rows they give
are sent. See [Serving](serving.md).

### insert

```lua
t:insert(row or { row, ... } or stream)
```

Adds a row, and fails if its key is there. See [Serving](serving.md).

### upsert

```lua
t:upsert(row or { row, ... } or stream)
```

Adds a row, or replaces the row with its key. See [Serving](serving.md).

### update

```lua
t:update(row)
```

Changes the fields a row gives of the row with its key. See [Serving](serving.md).

### delete

```lua
t:delete(key)
```

Removes the row with the key. See [Serving](serving.md).

## What a reply to come does {#reply}

### wait

```lua
reply:wait()
```

What the pipelined method gives, once it comes, or its failure. See
[Serving](serving.md).

### cancel

```lua
reply:cancel()
```

Asks the server to stop the request. See [Serving](serving.md).

## What a database does {#database}

A database is what `connect()` gives for `postgres://` or `mysql://`.

### query

```lua
db:query(sql, ...) --> stream
```

The rows a statement gives, read whole. What follows the statement are its parameters.
See [PostgreSQL and MySQL](databases.md).

### execute

```lua
db:execute(sql, ...)
```

Runs a statement, and gives how many rows it changed. See
[PostgreSQL and MySQL](databases.md).

### transaction

```lua
db:transaction(function() ... end)
```

Commits what the function did if it returns, and rolls it back if it fails. See
[PostgreSQL and MySQL](databases.md).

### prepare

```lua
db:prepare(id, function() ... end)
```

Prepares what the function writes, to be committed later. See
[Transactions across stores](transactions.md).

### commit

```lua
db:commit(id)
```

Commits a prepared transaction. See [Transactions across stores](transactions.md).

### rollback

```lua
db:rollback(id)
```

Drops a prepared transaction. See [Transactions across stores](transactions.md).

### prepared

```lua
db:prepared()
```

The transactions that are prepared. See [Transactions across stores](transactions.md).

## What a transaction manager does {#manager}

### run

```lua
tm:run(function(tx) ... end)
```

Runs the function as one transaction across the stores, and gives what it returns. See
[Transactions across stores](transactions.md).

### recover

```lua
tm:recover()
```

Finishes what is left of transactions that were decided, and gives what it did. See
[Transactions across stores](transactions.md).

### pending

```lua
tm:pending()
```

The parts that wait to be committed in a participant that could not be reached. See
[Transactions across stores](transactions.md).

## What a transaction across stores does {#transaction}

### with

```lua
tx:with(name, function(...) ... end, ...)
```

Prepares what the function writes in a participant, and gives what it returns. See
[Transactions across stores](transactions.md).
