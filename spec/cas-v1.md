# ANSI content-addressed store v1

An object is the canonical JSON encoding of:

```text
{kind, schema, data, links}
```

Object IDs are `b3:` followed by the lowercase BLAKE3 digest derived with the
domain `ansi 2026-08 cas object`. Object keys are sorted lexicographically;
arrays preserve order; JSON strings use the standard JSON escaping rules.

Every linked object must exist. An object's SQL `kind` and `schema` columns
must equal the addressed document. The bytes stored in `object_json` must be
the canonical encoding, not merely an equivalent JSON document.

Derivations use the same canonical JSON rules and the separate domain
`ansi 2026-08 cas derivation`. Their ordered input index must equal the inputs
in the addressed derivation document. Every input and output must exist.

Refs and object indexes are rebuildable projections. They are not content
addresses. Every target must exist, and index positions are contiguous from
zero within each namespace.

Compatibility vectors live in `spec/vectors/cas-v1.json`.
