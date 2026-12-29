//! Index suggestions must match the predicates of the generated SELECT.
use octofhir_sof::{Dialect, IndexKind, SqlGenerator, ViewDefinition};
use serde_json::json;

fn view(path: &str) -> ViewDefinition {
    ViewDefinition::from_json(&json!({
        "resource": "Patient",
        "where": [{"path": path}],
        "select": [{"column": [{"name":"pid", "path":"id", "type":"id"}]}]
    }))
    .unwrap()
}

#[test]
fn scalar_equality_requires_an_explicit_cardinality_contract() {
    let v = view("gender = 'female' and active.exists()");
    let defaults = SqlGenerator::new().recommend_indexes(&v).unwrap();
    assert_eq!(defaults.len(), 1);
    assert_eq!(defaults[0].kind, IndexKind::Presence);
    assert_eq!(defaults[0].field, "active");
    assert_eq!(
        defaults[0].ddl,
        r#"CREATE INDEX ON "patient" ((resource ? 'active')) WHERE status <> 'deleted' AND resource ? 'active';"#
    );

    let advice = SqlGenerator::new()
        .with_scalar_field("gender")
        .with_row_filter(None)
        .recommend_indexes(&v)
        .unwrap();
    assert_eq!(advice.len(), 2);
    assert_eq!(advice[0].kind, IndexKind::ScalarEquality);
    assert_eq!(advice[0].field, "gender");
    assert_eq!(
        advice[0].ddl,
        r#"CREATE INDEX ON "patient" ((resource -> 'gender'));"#
    );
    assert_eq!(
        advice[1].ddl,
        r#"CREATE INDEX ON "patient" ((resource ? 'active')) WHERE resource ? 'active';"#
    );
    assert!(advice.iter().all(|index| !index.rationale.is_empty()));
}

#[test]
fn constants_and_reversed_equalities_share_one_index() {
    let v = ViewDefinition::from_json(&json!({
        "resource":"Patient",
        "constant":[{"name":"choice","valueString":"unknown"}],
        "where":[{"path":"%choice = gender"},{"path":"active.exists()"},{"path":"gender = 'unknown'"}],
        "select":[{"column":[{"name":"pid","path":"id"}]}]
    }))
    .unwrap();
    let indexes = SqlGenerator::new()
        .with_scalar_field("gender")
        .recommend_indexes(&v)
        .unwrap();
    assert_eq!(indexes.len(), 2);
    assert_eq!(indexes[1].field, "active");
    assert_eq!(
        indexes[0].ddl,
        r#"CREATE INDEX ON "patient" ((resource -> 'gender')) WHERE status <> 'deleted';"#
    );
}

#[test]
fn composite_equality_follows_required_predicates_across_where_clauses() {
    let v = ViewDefinition::from_json(&json!({
        "resource":"Patient",
        "constant":[{"name":"choice","valueString":"female"}],
        "where":[
            {"path":"(%choice = gender and active = true) and gender = 'female'"},
            {"path":"birthDate = '1980-01-01'"}
        ],
        "select":[{"column":[{"name":"pid","path":"id"}]}]
    }))
    .unwrap();
    let pg = SqlGenerator::new()
        .with_scalar_field("active")
        .with_scalar_field("birthDate")
        .with_scalar_field("gender");
    let advice = pg.recommend_indexes(&v).unwrap();
    assert_eq!(advice.len(), 4);
    let fields = ["gender", "active", "birthDate"];
    for (item, field) in advice.iter().zip(fields) {
        assert_eq!(item.kind, IndexKind::ScalarEquality);
        assert!(item.fields().eq([field]));
    }
    let composite = &advice[3];
    assert_eq!(composite.kind, IndexKind::CompositeEquality);
    assert!(composite.fields().eq(fields));
    let ddl = r#"CREATE INDEX ON "patient" ((resource -> 'gender'), (resource -> 'active'), (resource -> 'birthDate'))"#;
    assert_eq!(composite.ddl, format!("{ddl} WHERE status <> 'deleted';"));
    let all_rows = pg.with_row_filter(None).recommend_indexes(&v).unwrap();
    assert_eq!(all_rows[3].ddl, format!("{ddl};"));
}

#[test]
fn composite_requires_distinct_mandatory_declared_scalar_equalities() {
    let pg = SqlGenerator::new()
        .with_scalar_field("gender")
        .with_scalar_field("active");
    for path in [
        "gender = 'female' and gender = 'female'",
        "gender = 'female' and active.exists()",
        "gender = 'female' and (active = true or active = false)",
        "gender = 'female' and birthDate = '1980-01-01'",
        "active = true and contact.gender = 'female'",
    ] {
        let advice = pg.recommend_indexes(&view(path)).unwrap();
        assert!(
            advice
                .iter()
                .all(|item| item.kind != IndexKind::CompositeEquality),
            "{path}"
        );
    }
}

#[test]
fn avoid_suggestions_for_unrelated_scopes_or_unknown_sources() {
    let pg = SqlGenerator::new().with_scalar_field("gender");
    for path in [
        "contact.gender = 'female'",
        "contact.where(gender = 'female').exists()",
        "gender = 'female' or active.exists()",
        "name.given.exists()",
    ] {
        assert!(
            pg.recommend_indexes(&view(path)).unwrap().is_empty(),
            "{path}"
        );
    }
    let v = view("active.exists()");
    for generator in [
        SqlGenerator::new().with_dialect(Dialect::DuckDb),
        SqlGenerator::new().with_dialect(Dialect::Ansi),
        SqlGenerator::new().with_source("authorized_records"),
        SqlGenerator::new().with_row_filter(Some("{base}.visible".into())),
    ] {
        assert!(generator.recommend_indexes(&v).unwrap().is_empty());
    }
}

#[test]
fn inferred_table_names_must_be_safe_and_fit_postgres() {
    for name in ["Patient data".to_string(), "A".repeat(64)] {
        let mut v = view("active.exists()");
        v.resource = name;
        assert!(SqlGenerator::new().recommend_indexes(&v).is_err());
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_can_use_each_suggestion_for_its_generated_query() {
    use serde_json::Value;
    use sqlx_core::{
        connection::Connection, query_as::query_as, raw_sql::raw_sql, sql_str::AssertSqlSafe,
    };
    use sqlx_postgres::PgConnection;

    fn index_scan(node: &Value) -> Option<&Value> {
        if node.get("Index Name").is_some() {
            return Some(node);
        }
        node["Plans"].as_array()?.iter().find_map(index_scan)
    }

    let Ok(url) = std::env::var("SOF_CONFORMANCE_DB") else {
        return;
    };
    for (path, kind, expected) in [
        ("gender = 'unknown'", IndexKind::ScalarEquality, "yes"),
        ("active.exists()", IndexKind::Presence, "yes"),
        (
            "gender = 'female' and birthDate = '1980-01-01'",
            IndexKind::CompositeEquality,
            "both",
        ),
    ] {
        let mut db = PgConnection::connect(&url).await.unwrap();
        // A fresh connection gives each case one temporary table and only
        // its suggested index. Let the planner choose its own scan strategy.
        raw_sql(
            r#"
            SET search_path = pg_temp, pg_catalog;
            CREATE TEMP TABLE patient (resource jsonb, status text);
            INSERT INTO patient
            -- Each individual composite predicate matches half of the data.
            SELECT jsonb_build_object('id', i::text,
                'gender', CASE WHEN i%2=0 THEN 'female' ELSE 'male' END,
                'birthDate', CASE WHEN i%2=0 THEN '1990-01-01' ELSE '1980-01-01' END), 'created'
            FROM generate_series(1, 20000) i;
            INSERT INTO patient VALUES
                ('{"id":"both","gender":"female","birthDate":"1980-01-01"}', 'created'),
                ('{"id":"gone","gender":"female","birthDate":"1980-01-01"}', 'deleted'),
                ('{"id":"yes","active":false,"gender":"unknown"}', 'created'),
                ('{"id":"deleted","active":true,"gender":"unknown"}', 'deleted'),
                ('{"id":"null","active":null}', 'created'),
                ('{"id":"empty","active":[]}', 'created');
        "#,
        )
        .execute(&mut db)
        .await
        .unwrap();
        let generator = SqlGenerator::new()
            .with_scalar_field("gender")
            .with_scalar_field("birthDate");
        let v = view(path);
        let advice = generator.recommend_indexes(&v).unwrap();
        let index = advice.iter().find(|item| item.kind == kind).unwrap();
        raw_sql(AssertSqlSafe(index.ddl.clone()))
            .execute(&mut db)
            .await
            .unwrap();
        raw_sql("ANALYZE patient").execute(&mut db).await.unwrap();
        let sql = generator.generate(&v).unwrap().sql;
        let explain = format!("EXPLAIN (ANALYZE, TIMING OFF, FORMAT JSON) {sql}");
        let (plan,): (Value,) = query_as(AssertSqlSafe(explain))
            .fetch_one(&mut db)
            .await
            .unwrap();
        let scan = index_scan(&plan[0]["Plan"]).unwrap_or_else(|| panic!("{path}: {plan}"));
        if kind == IndexKind::CompositeEquality {
            let condition = scan["Index Cond"].as_str().unwrap();
            assert!(
                index.fields().all(|field| condition.contains(field)),
                "{plan}"
            );
        }
        let rows: Vec<(String,)> = query_as(AssertSqlSafe(sql))
            .fetch_all(&mut db)
            .await
            .unwrap();
        assert_eq!(rows, vec![(expected.to_owned(),)]);
    }
}
