# Missing values

A field that a row lacks is `nil`, and so is an empty CSV field. In hawk, indexing
`nil` gives `nil`, and `<`, `<=`, `>` and `>=` with `nil` are false. So
Ordering text against a number with `<`, `<=`, `>` or `>=` is false, so
`where "qty > 1"` skips a row whose `qty` is `n/a`.

`where "customer.country == 'UK'"` and `where "qty > 1"` skip rows without those
fields. A misspelt name behaves the same way and is not reported. Arithmetic on `nil`
is still an error.
