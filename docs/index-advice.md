# PostgreSQL index advice for ViewDefinitions

Call `recommend_indexes` with the same `SqlGenerator` settings you use for the query. The method returns proposed DDL and a rationale for each candidate. It runs offline and never applies DDL. Normal query generation does no index analysis.

```rust
use octofhir_sof::{Error, SqlGenerator, ViewDefinition};
use serde_json::json;

fn main() -> Result<(), Error> {
    let view = ViewDefinition::from_json(&json!({
        "resource": "Patient",
        "where": [{"path": "gender = 'unknown' and active.exists()"}],
        "select": [{"column": [{"name": "pid", "path": "id"}]}]
    }))?;
    let generator = SqlGenerator::new().with_scalar_field("gender");
    for index in generator.recommend_indexes(&view)? {
        println!("{:?} on {} — {}", index.kind, index.field, index.rationale);
        println!("{}", index.ddl);
    }
    Ok(())
}
```

The example produces two independent candidates.

```sql
CREATE INDEX ON "patient" ((resource -> 'gender')) WHERE status <> 'deleted';
CREATE INDEX ON "patient" ((resource ? 'active')) WHERE status <> 'deleted' AND resource ? 'active';
```

- **Scalar equality** requires a declared scalar field and a literal on the opposite side of `=`. Only call `with_scalar_field` if storage guarantees the property is scalar whenever present. This setting also changes query generation. The index targets JSONB extraction with `->`.
- **Presence** requires a direct field with argument-free `exists()`. The partial index covers only records containing the key. The query still checks explicit nulls and empty arrays. A frequently populated field like `active` may offer little benefit. Check whether an existing `jsonb_ops` GIN index already covers the key test.

## Combined filters

For a Patient view requiring both `gender = 'unknown'` and `active = true`,
declare both scalar fields with
`SqlGenerator::new().with_scalar_field("gender").with_scalar_field("active")`.
The two equalities can appear in one `and` expression or in separate
`where` entries. After the single-field candidates, the generator suggests
one `IndexKind::CompositeEquality` alternative.

```sql
CREATE INDEX ON "patient" ((resource -> 'gender'), (resource -> 'active')) WHERE status <> 'deleted';
```

Use `index.fields()` to read the individual keys in order. For compatibility,
`index.field` keeps the single name for individual indexes and contains
`gender,active` for this composite example. The analyzer takes distinct
required scalar equalities in first-seen order. Presence tests never add
keys to the composite. With fewer than two or more than 32 distinct
equalities it returns only single-field candidates.

Compare the composite against individual candidates before installing
indexes. Pick the leading key with other frequent queries in mind. For
example, if views often filter by `active` alone, also test that key first.
The analyzer has no statistics to predict whether the combined filter
is selective enough to justify the write overhead.

## Scope and limits

The analyzer first checks that the view generates successfully. It resolves constants and visits required predicates in top-level `where` clauses, including parentheses and `and`. It skips disjunctions, negation, nested paths, projections and filters local to collection items. Filter values never enter the DDL.

The default live-row condition follows the generated SELECT. Using `with_row_filter(None)` removes that condition. Custom row filters, custom sources and other dialects produce no advice. The inferred table name must be a valid ASCII identifier of at most 63 bytes. Only fields matching `[A-Za-z][A-Za-z0-9_]*` qualify. Check that your search path resolves the quoted table to the intended schema.

## Review before deployment

The generator cannot see existing indexes, data distribution or workload. On a representative test database, compare `EXPLAIN (ANALYZE, BUFFERS)` for the generated query before and after testing one candidate at a time. Refresh statistics after creating an expression index. Check write throughput and index size as well as read latency. Repeatedly executing the same unnamed statement can create redundant indexes.
