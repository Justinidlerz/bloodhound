---
'@bloodhound-rs/core': minor
---

Separate source-map byte limits from `budgets.maxResourceBytes` by adding `budgets.maxSourceMapBytes` (default 64 MiB, aligned with the manifest source preview limit) and record a `source-map-byte-budget` coverage gap when a referenced source map exceeds the budget instead of silently omitting `location.original`.
