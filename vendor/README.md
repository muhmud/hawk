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
- **Lambdas** (`lparser.c`, `llex.h`). `|r => r.qty * 2|` is
  `function(r) return r.qty * 2 end`. With no parameters before a `=>`, as in
  `|qty * 2|`, it is `function(_ENV) return qty * 2 end`, so every free name is a
  field of the argument. hawk tells the two apart by the name of the first
  parameter; see `scoped()` in `src/script/row.rs`.
- **A call takes a lambda without parentheses** (`lparser.c`, `lparser.h`), as in
  `where |qty > 1|`. A `|` is read this way after a name known to hold a function,
  after a method name, and after a call written without parentheses. A local is
  known if it was declared with a function. A global is known if it is in the table
  at `hawk.functions` in the registry, which hawk fills in `functions()` of
  `src/script/mod.rs` and Lua adds to at `function f` and `f = function`. A global
  assigned a constant, a table or the result of an operator, as in `max = 5`, is no
  longer known. Without
  that table, as when running Lua's tests, only locals are known.
- **A full userdata can stand for a number** (`lapi.c`, `lbaselib.c`).
  `lua_tonumberx()` and `lua_tointegerx()` call the `__tonumber` field of a
  userdata's metatable with the userdata, and use the number it returns. This is what
  lets `math.sqrt()` and `string.format()` take a hawk decimal; see `Typed` in
  `src/script/typed.rs`. `tonumber()` does the same. Arithmetic in the VM does not
  use it, so the operators of a userdata are still its metamethods.
  NOTE: `__tonumber` must not raise an error, as `lua_tonumberx()` is also called
  from outside a protected call.

NOTE: `mlua-sys` compiles Lua in its build script, which does not watch these files.
After changing them, run `cargo clean -p mlua-sys`, and `cargo clean --release -p
mlua-sys` for a release build.

To check a change against Lua's own tests, build a `lua` interpreter from
`lua-5.4.9/*.c` and the `lua.c` of the Lua 5.4.9 release, and run `all.lua` from
`lua-5.4.9-tests` with `-e "_U=true"`.
