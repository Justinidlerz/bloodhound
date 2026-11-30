---
'@bloodhound-rs/manifest': minor
---

Export `promoteManifestFindings` from the package root and `/utils` to promote matching findings' severities (defaulting to `'error'`) based on configurable rule, target, operation, confidence, snippet, detail, and source path conditions without downgrading existing severities or mutating the input report, and recalculate `summary.errors` and `summary.warnings`.
