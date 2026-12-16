# Building

```sh
cargo build --release      # needs a C compiler, for the bundled Lua
cargo test
nix build                  # result/bin/hawk
nix develop                # a shell with the Rust toolchain
```
