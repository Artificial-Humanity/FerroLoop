# Vendor adapter test fixtures

- `codex/models_cache.json` and `muse/*.json`: hand-written from the observed schema of the
  vendors' model cache files (Codex CLI 0.172.0 `~/.codex/models_cache.json`; Muse Code 1.4.25
  `$XDG_DATA_HOME/muse/model-catalog/*.json`, `schema_version` 3; observed 2026-11-29). Model
  ids, labels and values are invented; field names and types match the real files. Rows cover
  the parser edge cases (hidden, duplicate, blank and missing fields, unknown fields).
