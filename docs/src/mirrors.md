# Mirrors

A mirror is a copy of a store that another hawk serves, kept up to date as the store takes
commits. It takes over when the first is lost, and serves reads meanwhile.

```lua
-- db1: the primary
local shop = store("data", { keep = "7d" })
shop:table("orders", orders)
serve("hawk://:7070"):store("shop", shop)

-- db2: a mirror of it
local shop = mirror("hawk://:7070/shop", "copy", { name = "db2" })
shop:table("orders", orders)
serve("hawk://:7071"):store("shop", shop)
```

- `mirror(url, dir)` copies the store at `url` into `dir` the first time, and afterwards goes
  on from where it was. It gives a store, as `store()` does, which refuses writes. The program
  then goes on until Ctrl-C.
- A peer that writes to a served mirror has its write made by the primary; see Writing through
  a mirror below.
- The primary has to keep its log, with `keep`. A mirror that was away for longer than that
  is copied again.
- A mirror has the tables that the primary has. Declare those that the program uses, with the
  same schema. `rows`, `seed` and `shop:once()` do nothing on a mirror, whose rows come from
  the primary.
- `shop:on_commit(fn)` is called on a mirror for each commit as it is applied. A reader's
  position can be kept only by the primary, so `follow()` there.
- `mirror()` takes the options of `store()`, where `keep` is `"1d"` if it is left out, and:
  - `name`, by which the primary knows the mirror. Left out, it is the machine's name and the
    directory. Two mirrors of one name take each other's place.
  - `token`, which the primary and the other mirrors ask for.
  - `live = false`, which copies what there is now and returns, e.g. from cron.
  - `replace = true`, which drops commits that the primary never had; see Failover below.
- A mirror keeps itself connected. It tries again after 200 milliseconds, then twice as long
  each time, up to 30 seconds. The primary only notes which mirrors are there.
- `shop:status()` gives the `role`, `"primary"`, `"mirror"` or `"deposed"`, the `term`, the
  `lsn` of the last commit it shows, and the last it has `logged`. On a mirror it also has the
  `state` of its connection, `"following"`, `"reconnecting"` or `"stopped"`, the address of the
  `primary`, its `lag` in commits, and the last `error`. A remote store has it too.
- `shop:mirrors()` on the primary lists the mirrors that have connected since it started, each
  with its `name`, whether it is `connected`, what it has `logged` and `applied`, and its `lag`.
- NOTE: a mirror's log is written by the thread that runs the program, so a long handler on a
  mirror holds up the records after it.

## Writing through a mirror

A peer connected to a mirror can write as it would to the primary. The mirror sends the write
on to its primary, and answers once it has the commit itself, so what the peer reads next
from the mirror shows it.

```lua
local shop = connect("hawk://db2:7071/shop")
shop:table("orders"):insert { id = 7, qty = 1 }
print(shop:table("orders"):get(7).qty)   -- 1, read from the mirror
```

- `insert`, `update`, `upsert`, `delete`, `settle` and a prepared `run` go to the primary at once.
  Another `run` is tried on the mirror first. If it tries to write, it is run again, whole, on
  the primary. Its first run is undone, so only what it does outside the store, e.g. `print()`,
  happens twice.
- The requests that the peer sent after a write wait until the mirror has it.
- The answer is the primary's, including its errors. The write is the primary's commit, with
  its `confirm`: the mirror answers only once the primary confirms it and the mirror has
  applied it.
- If the mirror has not applied the commit within a minute, the peer is told so. The write
  stands on the primary all the same.
- A mirror forwards only hawk's own protocol. Writes over HTTP or SQL to a mirror are refused.
- The mirror connects to the primary at the address it mirrors, with its `token`.

## Waiting for mirrors

A commit returns once it is on the primary's disk, and mirrors get it a moment later. A crash
that loses the primary for good then loses the last commits. `mirrors` has commits wait:

```lua
local shop = store("data", {
  keep    = "7d",
  mirrors = { confirm = 1, at = "disk", timeout = "5s" },
})
```

- `confirm` is how many mirrors must have a commit on disk before it stands. 0 waits for none.
- `at = "applied"` also waits until those mirrors show it, so that a read there finds it.
  `"disk"` is what is taken if it is left out.
- With fewer mirrors connected than `confirm`, a write is refused.
- A commit that is not confirmed within `timeout` is undone, and whoever made it gets an error.
  The commits after it are undone with it, as they may have read its rows.
- Nobody is shown a commit that is not confirmed: not a reader, a mirror, or a request that
  only reads. Such a request waits with its answer.
- NOTE: a mirror that was lost may still have a commit that was undone. If that mirror is
  promoted before it hears of it, the commit is back. Make a write that is tried again safe to
  repeat, e.g. an upsert by key.
- The program goes on with other requests while some wait, and one round trip confirms all
  that came before it.
- `shop:transaction(fn, { confirm = 0 })` is for one commit that need not wait.
- What the program commits before it serves, e.g. in the rows of a table, waits for mirrors and
  is never undone.

With one mirror and `confirm = 1`, writes stop when either is down. With two mirrors, any one
of the three can be lost.

## Failover

Promotion is by hand. Stop the primary if it is still there, and then, on a mirror:

```lua
shop:promote { others = { "hawk://db3:7071/shop" } }
```

- `others` is the addresses of the other mirrors, and `{}` if there are none. `promote()` has
  them promise to take nothing more of the old primary, and gives the new term.
- It fails if a confirmed commit could be lost: if too few mirrors answer, or if one of them
  has more of the log. The error names that one, to promote instead. With M mirrors,
  M - `confirm` + 1 have to answer. `force = true` promotes the mirror anyway.
- With `confirm = 0`, commits that had not reached a mirror are lost with the primary.
- `connect(url):promote { ... }` does the same from anywhere.
- Give each mirror a list of every address where a primary may be, and it finds the new one:
  `mirror({ "hawk://db1:7070/shop", "hawk://db2:7071/shop" }, "copy")`.
- A mirror that was promoted stays the primary when its program starts again, unless one of its
  addresses has a later one.
- The old primary comes back as a mirror, with `mirror()` in place of `store()`. If it has
  commits that the new primary never had, it says so and stops. `replace = true` drops them,
  and copies the store again.
- An old primary that has heard of a promotion refuses writes. With `confirm` of 1 or more, one
  that has not heard cannot confirm any.
- NOTE: the new primary's program has to declare a table before it can write to it, and give
  `mirrors` if its own commits are to be confirmed.
