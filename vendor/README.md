# Vendored code

## lua-src

A copy of the `lua-src` crate, version 551.1.1, which `mlua` builds Lua from. Only
`lua-5.4.9/` is kept, and it carries hawk's changes to Lua. `Cargo.toml` points
`lua-src` here with `[patch.crates-io]`.

`lua-hawk.patch` is the difference from stock Lua 5.4.9, for carrying the changes to
a later Lua. Each change is marked `hawk:` in the source.

- **Tables keep insertion order** (`ltable.c`, `lobject.h`). `pairs()` gives the array
  part and then the keys of the hash part in the order they were added.
- **A constructor keeps the order written** when it mixes listed and named entries
  (`lparser.c`). `{ "id", total = f, "name" }` iterates as `1, total, 2`.
- **`==` asks a full userdata** (`lvm.c`). When one side is a full userdata and the
  other a number or a string, `__eq` is called.
- **Lambdas** (`lparser.c`). `|r| r.qty * 2` is `function(r) return r.qty * 2 end`.

NOTE: `mlua-sys` compiles Lua in its build script, which does not watch these files.
After changing them, run `cargo clean -p mlua-sys`, and `cargo clean --release -p
mlua-sys` for a release build.

To check a change against Lua's own tests, build a `lua` interpreter from
`lua-5.4.9/*.c` and the `lua.c` of the Lua 5.4.9 release, and run `all.lua` from
`lua-5.4.9-tests` with `-e "_U=true"`.
