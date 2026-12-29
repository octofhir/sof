# PostgreSQL projections and indexes

The generator reads a JSONB column named `resource`. Its default source is
the lowercased resource type with the predicate `status <> 'deleted'`.
Adapt the examples to the physical source and visibility rules. No index
is created by the generator.

For suggested DDL based on the view's filters, see
[PostgreSQL index advice](index-advice.md).

## Sharing work across columns and alternatives

Within a single column list, PostgreSQL can reuse a nested navigation such
as `name.given` for the collection itself and for argument-free `first()`,
`last()`, `count()`, `empty()` and `exists()`. Each focus gets its own
expansion. Sibling paths with a multi-step parent, such as
`contact.name.given` and `contact.name.family`, share the parent as a
PostgreSQL `jsonb[]`. The generator keeps the final expansion separate
for each leaf, so a missing family never removes a given name.
Columns in the same list can also share an identical parsed `where()`
expression. For example, `contact.where(gender = 'female').name.family`
and `contact.where(gender = 'female').gender` filter the contacts once.
Different predicates and nested select scopes are evaluated independently.

When every `unionAll` alternative shares the same nonempty join list,
the generator emits one traversal and a lateral `VALUES` row per alternative.
This also works when every branch declares the same `forEach`,
`forEachOrNull` or ordered list of `repeat` paths. Traversal expressions
must match exactly. This preserves duplicate rows and the parent `%rowIndex`. Simple projections
and branches with distinct joins keep separate queries. During `repeat`,
each plain navigation skips nodes missing its first key. Other paths on
the same node can still contribute children.

## Paired measurements

The SQL on FHIR UsCoreBloodPressures example selects systolic and diastolic
measurements with two adjacent `forEach` expressions of the form
`component.where(code.coding.exists(predicate)).first()`.
PostgreSQL traverses the components once and evaluates both predicates on
the same coding rows. The first matching component in input order wins
independently for each predicate. One component may match both. If either
is missing the resource contributes no row, as required by the two inner
selections. Each selected item has `%rowIndex` zero.

The optimization requires identical outer fields and plain inner navigation
paths. Different paths and `forEachOrNull` retain independent traversals.
Within each selection, scalar columns such as `value.ofType(Quantity).value`
and `value.ofType(Quantity).unit` reuse a normalized `valueQuantity`
collection. Multiple matches for a scalar column still raise an error.

## Filtering nested arrays

For `contact.where(gender = 'female').telecom.where(system = 'email')`,
PostgreSQL filters contacts before expanding their telecom entries. The
generator keeps intermediate matches as rows and numbers the survivors
for `forEach`. If nothing matches, `forEachOrNull` still emits one null
row at index zero.

For these paths, `count()`, `empty()` and `exists()` count rows directly.
The predicate form `exists(condition)` also checks all elements. This
preserves an error if a subsequent item has multiple values where a
singleton is required. The optimization covers property navigation and
`where()` chains starting from a field. Other methods retain their usual
collection semantics.

## Extensions, choice fields and reference keys

PostgreSQL evaluates nested extension URLs directly on the expanded rows.
For example, `extension('race').extension('cat').value.ofType(Coding).code`
uses the `valueCoding` property on the matching inner extension. Use a
collection column when multiple extensions can match the same URL.

`getReferenceKey(Patient)` extracts the logical ID from paths such as
`Patient/p1` and `/Patient/p1/_history/2`. For `#p1`, the contained resource
type takes precedence over `Reference.type`, which serves as a fallback.
The untyped form returns the local ID without requiring a type match.
Empty IDs, absolute URLs with `://` and `urn:` values yield no key.
These functions do not fetch resources or contact external servers.

## Repeating fields

A path like `name.given` expands each level and keeps the original order.
`forEach` enumerates the flattened values with ordinality. For two names
with given names `["Ada", "May"]` and `["Ann"]`, the resulting `%rowIndex`
values are 0, 1 and 2. With no matches, `forEachOrNull` retains one row
with index 0. Include the index and an explicit outer ORDER BY when callers
require sorted SQL results.

Use a collection column when all values belong in one result cell. Use
`first()` or `last()` only when selecting an endpoint is intentional. A
scalar column with multiple values still raises a cardinality error.

## Equality on a known scalar

For a validated Patient table, declare the top-level primitive `gender`
as non-repeating when generating a view with `gender = 'unknown'`.

```rust
let sql = SqlGenerator::new()
    .with_scalar_field("gender")
    .generate(&view)?.sql;
```

The declaration is a contract with the source. The field can be absent
but must never contain arrays or explicit JSON null. Only declare fields
that meet this condition. It applies to root predicates, leaving predicates
inside collections such as `contact.where(gender = 'male')` independent.
Without the declaration, comparisons check singleton cardinality.

The matching B-tree expression uses JSONB extraction with `->`.

```sql
CREATE INDEX patient_gender ON patient ((resource -> 'gender'))
WHERE status <> 'deleted';
```

## Presence of a rare field

For `deceasedBoolean.exists()`, the predicate uses the JSONB key operator
`?` and checks for JSON null and empty arrays. A boolean false is present.
A small partial index can be sufficient for a single rare key.

```sql
CREATE INDEX patient_deceased_present ON patient ((resource ? 'deceasedBoolean'))
WHERE status <> 'deleted' AND resource ? 'deceasedBoolean';
```

For many different keys, an existing GIN index using `jsonb_ops` can also
support this operator. A [`jsonb_path_ops` index](https://www.postgresql.org/docs/14/datatype-json.html#JSON-INDEXING) cannot service `?` directly.
Measure write costs before adding a broad index.

Run ANALYZE on representative data and compare EXPLAIN (ANALYZE, BUFFERS)
for the generated SELECT. A partial index requires the query to imply its
predicate. A custom source without the status condition needs a corresponding
index definition. For common values a sequential scan may be cheaper.
