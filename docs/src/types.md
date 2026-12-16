# Types

- Types that CSV, text and JSON have no way to write down are made by converting.
  Each type is a function of a value, and `cast(column, type)` converts a column
  wherever a column is named:

  ```lua
  select { "customer", id = cast("id", uuid), price = cast("price", money) }
  { "customer", total = sum(cast("net", money, "EUR", 2)) }
  where |ip(addr):within("10.0.0.0/8") and decimal(amount) > 0.5|
  ```

  | Type | Holds | Read from and written as |
  |---|---|---|
  | `int128` | a whole number of up to 128 bits | `18446744073709551614` |
  | `decimal` | an exact number of any size | `12.50` |
  | `money` | a decimal in a currency | `12.50 EUR` |
  | `uuid` | a UUID | `0188a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b` |
  | `ip` | an IPv4 or IPv6 address, or a network | `10.1.2.3`, `10.0.0.0/8` |
  | `bytes` | bytes | the bytes of the text; written as hex, `6869` |
  | `timestamp` | a moment, the same everywhere | `2024-03-01T12:00:00Z`; a number is seconds since 1970 |
  | `datetime` | a date and time with no zone | `2024-03-01T12:00:00` |
  | `date` | a date | `2024-03-01` |
  | `time` | a time of day | `12:00:00` |
  | `duration` | a length of time | `1h 30m`, `PT90S`; a number is seconds |
  | `enum { ... }` | one of a list of labels | the label |

  - `cast` passes anything after the type on to it, such as the currency above.
  - `+`, `-`, `*` and `/` on an `int128` or a `decimal` are exact, and dividing gives
    a `decimal`. A plain number that meets one is taken as written, so
    `decimal("10") * 1.1` is `11.0`.
  - Money adds to and compares with money of its own currency, and is multiplied and
    divided by numbers. Mixing currencies is an error. `m.amount` and `m.currency`
    give its parts.
  - `money(amount, currency, places)` keeps the money to that many decimal places.
    It is rounded when made and after each sum, half away from zero, so
    `money(10, "EUR", 2) / 3` is `3.33 EUR`. Without `places` nothing is rounded.
    A fourth argument is how to round: `"half_up"` (the default), `"half_even"`,
    which is banker's rounding, `"half_down"`, `"up"`, `"down"`, `"ceiling"` or
    `"floor"`.
  - `format(value, style, places)` gives the text of a value in a chosen form. Either
    of `style` and `places` can be left out. `places` rounds a number or money, and
    money without it keeps the places it has. `style` is a pattern for money, in
    which `%a` is the amount and `%c` the currency; `"hex"`, `"base64"` or `"text"`
    for bytes; `"plain"` or `"upper"` for a uuid; and a `strftime` pattern for a date
    or time. `format(m, "%c %a", 2)` is `EUR 1234.50`.
  - Dates and times are read as ISO 8601. Any other form needs its `strptime`
    format: `timestamp(r.at, "%d/%b/%Y:%H:%M:%S %z")`, or
    `cast("at", timestamp, "%d/%b/%Y:%H:%M:%S %z")`. A timestamp read without an
    offset is in UTC, and a timestamp gives its date, time and parts in UTC.
  - A time zone is named after the value, or after its format, e.g.
    `"Europe/London"`. For a `timestamp` it says where a date and time without an
    offset is: `timestamp("2024-07-01 13:00", "Europe/London")`. For the other three
    it says where to read the clock at a timestamp:
    `datetime(ts, "America/New_York")`, `date(ts, "Europe/London")`.
    `format(ts, "%H:%M %Z", "Asia/Tokyo")` writes a timestamp as the clock there
    reads. To group by local days, bucket the local datetime:
    `bucket(datetime(ts, "Europe/London"), days(1))`.
  - Two dates or times of one type subtract to a `duration`, and take `+` and `-`
    with one. `seconds(n)`, `minutes(n)`, `hours(n)` and `days(n)` make durations,
    where a day is 24 hours. `t.year`, `t.month`, `t.day`, `t.weekday` (1 is Monday),
    `t.hour`, `t.minute` and `t.second` give the parts, `t.unix` a timestamp's
    seconds since 1970, and `d.seconds` the length of a duration.
  - `bucket(column, size)` gives the start of the span of time a row falls in, which
    groups rows by time. Text in the column is read as a timestamp:

    ```lua
    select { minute = bucket("ts", minutes(1)), requests = count(), slow = max("ms") }
    ```
  - A window can reach back by time, with a `range` frame ordered by a date or time:

    ```lua
    select { "ts", recent = sum("ms"):window { order = cast("ts", timestamp), unit = "range", preceding = minutes(5) } }
    ```
  - An enum is a type a program makes from a list. Its values order by their place in
    the list, against each other and against a label, and a value outside the list is
    an error:

    ```lua
    level = enum { "low", "medium", "high" }
    return select { "ts", level = cast("level", level) }:where 'level >= "medium"'
    ```
