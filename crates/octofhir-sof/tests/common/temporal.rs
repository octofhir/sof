use octofhir_sof::{Dialect, SqlGenerator, ViewDefinition, create_table};
use serde_json::{Value, json};

/// Exercise the generated DDL and SELECT together, including values that
/// cannot round-trip through a native SQL timestamp.
pub fn materialize(dialect: Dialect) -> (String, Value) {
    let view = ViewDefinition::from_json(&json!({
        "resource":"Condition",
        "select":[{"column":[
            {"name":"onset_datetime","path":"onset.ofType(dateTime)","type":"dateTime"},
            {"name":"updated","path":"meta.lastUpdated","type":"instant"}
        ]}]
    }))
    .unwrap();
    let generated = SqlGenerator::new()
        .with_dialect(dialect)
        .generate(&view)
        .unwrap();
    let ddl = create_table("materialized_conditions", &generated.columns, dialect);
    let json_type = dialect.value_type(octofhir_sof::ColumnType::Json);
    let sql = format!(
        r#"
        CREATE TEMP TABLE condition (resource {json_type}, status TEXT DEFAULT 'created');
        INSERT INTO condition(resource) VALUES
          ('{{"onsetDateTime":"2024-02","meta":{{"lastUpdated":"2024-02-01T12:30:00.250+02:00"}}}}'),
          ('{{"onsetDateTime":"2024-02-01T10:30:00Z"}}');
        {ddl}
        INSERT INTO materialized_conditions {};
    "#,
        generated.sql
    );
    (
        sql,
        json!([
            {"onset_datetime":"2024-02","updated":"2024-02-01T12:30:00.250+02:00"},
            {"onset_datetime":"2024-02-01T10:30:00Z","updated":null}
        ]),
    )
}
