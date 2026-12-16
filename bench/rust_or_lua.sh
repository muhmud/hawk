#!/bin/sh
# Times the pipelines of examples/rust_or_lua.rs as Lua programs, to compare with the
# Rust program: bench/rust_or_lua.sh target/release/hawk orders.csv
hawk=$1 csv=$2
timed() {
  start=$(date +%s%N)
  "$hawk" "$2" >/dev/null
  echo "$1: $(( ($(date +%s%N) - start) / 1000000 )) ms"
}
timed "read" "source('$csv'):select { n = count() }:write()"
timed "filter function" "source('$csv'):where(function(r) return r.qty > 25 end):select { n = count() }:write()"
timed "filter lambda" "source('$csv'):where(|qty > 25|):select { n = count() }:write()"
timed "computed column" "source('$csv'):select { value = function(r) return r.qty * r.price end }:select { n = count() }:write()"
timed "map" "source('$csv'):map(function(r) if r.qty % 2 == 0 then return r end end):select { n = count() }:write()"
timed "group" "source('$csv'):select { 'customer', total = sum('qty') }:write()"
