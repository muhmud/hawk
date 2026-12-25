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
- **A constructor takes a quoted key** (`lparser.c`). `{ "order date" = "date" }` is
  `{ ["order date"] = "date" }`, for a key that is not a name.
- **`==` asks a full userdata** (`lvm.c`). When one side is a full userdata and the
  other a number or a string, `__eq` is called.
- **Lambdas** (`lparser.c`, `llex.h`). `|r => r.qty * 2|` is
  `function(r) return r.qty * 2 end`. With no parameters before a `=>`, as in
  `|qty * 2|`, it is `function(_ENV) return qty * 2 end`, so every free name is a
  field of the argument. hawk tells the two apart by the name of the first
  parameter; see `scoped()` in `src/script/row.rs`. `=>` is one token. The body may
  instead be assignments divided by `;`, and the lambda then returns nothing:
  `|qty = 2; note = "x"|` is `function(_ENV) qty = 2; note = "x" end`. Its text is
  not kept, and `lua_lambdaassigns()` (`lapi.c`) tells hawk it is one.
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

- **A lambda keeps the text of its expression** (`lparser.c`, `lzio.h`, `lzio.c`,
  `lobject.h`, `lfunc.c`, `lgc.c`, `lapi.c`). `lua_lambdabody()` pushes it, e.g.
  `qty > 1` for `|qty > 1|`, or nil for any other function. hawk reads it in
  `RowFunction::native()` of `src/script/row.rs` to work the expression out itself.
  The text is only kept when the reader gave the chunk in one piece, as
  `luaL_loadbuffer()` does and `luaL_loadfile()` does not.
- **A function keeps its text** (the same files). `lua_functiontext()` pushes it from
  the parameters to the `end`, e.g. `(a) return a end`, or nil for a lambda or a method.
  `shop:run()` sends it to another hawk; see `src/script/peer.rs`. It is kept as a
  lambda's is, when the reader gave the chunk in one piece.
- **A function keeps the compile-time constants it reads** (`lparser.c`, `lobject.h`,
  `lfunc.c`, `lgc.c`, `lapi.c`). Lua puts the value of `x` in the code after
  `local x <const> = 5`, so `x` is not an upvalue of a lambda that reads it.
  `lua_foldedconstant()` gives each name and value to `RowFunction::native()`, which
  would otherwise take `x` in the lambda's text for a column. A function keeps those that
  the functions inside it read from around it too, as it does their upvalues.
- **An upvalue knows whether a closure may assign it** (`lcode.c`, `lparser.c`,
  `lobject.h`, `lfunc.c`, `lvm.c`, `lundump.c`, `lapi.c`). The parser marks an upvalue
  that a function assigns, in that function and in those around it, and `pushclosure()`
  copies the mark to the `UpVal` that closures share. A function that only makes the
  one that assigns is marked too, so the mark is there before anything is assigned.
  `lua_upvaluefixed()` tells `RowFunction::native()` that a local keeps its value while
  a stream runs, so that a lambda's reads of it can be one read.
- **A decimal is a kind of number** (`lobject.h`, `lobject.c`, `ltm.c`, `lvm.c`,
  `ltable.c`, `lapi.c`, `lstate.h`, `lstate.c`, `lgc.c`, `lauxlib.c`, `lbaselib.c`,
  `lmathlib.c`). Beside integer and
  float there is the variant `LUA_VNUMDEC`. Its value is held in the integer field as
  a mantissa of 56 bits above a scale of 8, so `12.50` is the mantissa 1250 and the
  scale 2, and nothing is allocated for it. The mantissa is at most `DECMAX` either
  side of zero and the scale at most `LUA_DECSCALE`, which `src/decimal.rs` repeats.
  - `lua_pushdecimal()`, `lua_todecimal()` and `lua_isdecimal()` are its C API.
    `type()` gives `number` and `math.type()` gives `decimal`.
  - Lua itself works out `+`, `-`, `*` and unary minus of two decimals or a decimal
    and an integer, and orders and compares a decimal with any number.
  - Anything else goes to the metatable of decimals, which is `decmt` of the global
    state and apart from the metatable of other numbers. `lua_setmetatable()` and
    `lua_getmetatable()` on a decimal set and get it. That is a division, `//`, `%`,
    `^`, a float or a value of another type as the other operand, and a result that
    does not fit. hawk sets that metatable in `define()` of `src/script/typed.rs`.
  - Two integers divide by the `__div` of that metatable, so `7 / 2` is a decimal.
    `OP_DIV` and `OP_DIVK` in `lvm.c` leave them to `luaT_trybinTM()`, and `validop()`
    in `lcode.c` does not fold their division as the code is compiled. Without that
    metatable two integers divide to a float.
  - As a table key a decimal loses the zeros that end its fraction, and is an integer
    key if it has no fraction left, so `12.5` and `12.50` are one key and `3.00` is the
    key `3`.
  - `tonumber()` gives an integer for a decimal with no fraction and otherwise a
    float. `lua_tonumberx()` gives the nearest float, which is what `math.sqrt()`
    and `string.format("%.2f")` use. `math.abs()` and `math.max()` keep a decimal.

NOTE: `mlua-sys` compiles Lua in its build script, which does not watch these files.
After changing them, run `cargo clean -p mlua-sys`, and `cargo clean --release -p
mlua-sys` for a release build.

## mlua

A copy of the `mlua` crate, version 0.12.3: its `src/`, `Cargo.toml`, licence and
readme. `Cargo.toml` points `mlua` here with `[patch.crates-io]`. `mlua-hawk.patch` is
the difference in `src/` from the release. Each change is marked `hawk`.

- **`RawLua` is exported** (`lib.rs`). `IntoLua::push_into_stack()` and
  `FromLua::from_stack()` take one, so a type outside mlua can only write them with
  this. `Passed` in `src/script/row.rs` uses them to move a decimal to and from the
  Lua stack.
- **A decimal read as a `Value` is an `Other`** (`state/raw.rs`), which refers to the
  Lua value. Stock mlua would read it with `lua_tonumber()` and give a float.

To check a change against Lua's own tests, build a `lua` interpreter from
`lua-5.4.9/*.c` and the `lua.c` of the Lua 5.4.9 release, and run `all.lua` from
`lua-5.4.9-tests` with `-e "_U=true"`.
