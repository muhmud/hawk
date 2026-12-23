-- The names `.sample` makes, on which the reference's examples run.
-- NOTE: the start of docs/src/reference.md and the REPL chapter name what it makes.
orders = from {
  { id = 1, customer = "ann", item = "pen", qty = 3, price = 1.5, day = date("2026-03-02") },
  { id = 2, customer = "bob", item = "ink", qty = 1, price = 7.25, day = date("2026-03-02") },
  { id = 3, customer = "ann", item = "pad", qty = 2, price = 4.0, day = date("2026-03-03") },
  { id = 4, customer = "cat", item = "pen", qty = 10, price = 1.5, day = date("2026-03-04") },
  { id = 5, customer = "bob", item = "pen", qty = 4, price = 1.5, day = date("2026-03-05") },
  { id = 6, customer = "ann", item = "ink", qty = 1, price = 7.25, day = date("2026-03-06") },
}
customers = from {
  { customer = "ann", city = "Leeds" },
  { customer = "bob", city = "York" },
  { customer = "dan", city = "Hull" },
}
shop = store(nil, { keep = "1d" })
stock = shop:table("stock", schema({ item = types.text, name = types.text, qty = types.integer }, { key = "item" }))
stock:insert {
  { item = "pen", name = "Ballpoint pen", qty = 120 },
  { item = "ink", name = "Bottle of ink", qty = 8 },
  { item = "pad", name = "Writing pad", qty = 30 },
}
ticks = shop:table("ticks", schema({ at = types.timestamp, item = types.text, price = types.number }),
  { engine = "columns", order = "at" })
ticks:append {
  { at = timestamp("2026-03-02T09:00:00Z"), item = "pen", price = 1.5 },
  { at = timestamp("2026-03-03T09:00:00Z"), item = "pen", price = 1.6 },
  { at = timestamp("2026-03-04T09:00:00Z"), item = "ink", price = 7.25 },
}
