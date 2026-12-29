//! SQL generation from ViewDefinitions.
//!
//! Converts a [`ViewDefinition`] into a PostgreSQL query over FHIR resources
//! stored as JSONB. FHIRPath selectors, `where` filters and `constant`
//! references are parsed with the real `octofhir-fhirpath` parser and the AST is
//! lowered to SQL with a collection-aware model: every FHIRPath sub-expression
//! evaluates to a JSONB *array* (a FHIRPath collection), so a singleton and a
//! one-element collection behave identically and array navigation flattens the
//! way the spec requires.

use octofhir_fhirpath::parse_ast;

use crate::Error;
use crate::column::ColumnType;
use crate::view_definition::ViewDefinition;

mod boundary;
mod constants;
mod ddl;
mod dialect;
pub(crate) mod index_advice;
mod lower;

pub use ddl::{Dialect, create_table};

use lower::Lower;
// Re-exported for the in-memory evaluator (crate::eval), which shares the
// constant-handling logic.
pub(crate) use constants::{build_constants, substitute_constants};

/// Generates SQL queries from ViewDefinitions.
pub struct SqlGenerator {
    /// Alias used for the base table (e.g. `base` in `FROM patient base`).
    table_pattern: String,
    /// Optional row-status predicate template; `{base}` is replaced with the
    /// base alias. `None` disables row filtering entirely.
    row_filter: Option<String>,
    /// SQL dialect for the generated SELECT query.
    dialect: Dialect,
    /// Relation the view reads from instead of the resource-type table.
    source: Option<String>,
    scalar_fields: Vec<String>,
}

impl Default for SqlGenerator {
    fn default() -> Self {
        Self::new()
    }
}

impl SqlGenerator {
    /// Create a new SQL generator with default settings.
    pub fn new() -> Self {
        Self {
            table_pattern: "base".to_string(),
            row_filter: Some("{base}.status <> 'deleted'".to_string()),
            dialect: Dialect::Postgres,
            source: None,
            scalar_fields: Vec::new(),
        }
    }

    /// Create a new SQL generator with a custom base-table alias.
    pub fn with_table_pattern(table_pattern: impl Into<String>) -> Self {
        Self {
            table_pattern: table_pattern.into(),
            ..Self::new()
        }
    }

    /// Select the SQL dialect for the generated SELECT query. Defaults to
    /// [`Dialect::Postgres`]. `Dialect::Ansi` is treated as `Postgres`.
    pub fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = dialect;
        self
    }

    /// Set the row-status predicate. `{base}` is replaced with the base alias.
    /// Pass `None` to emit no row filter (useful for plain tables that have no
    /// `status` column).
    pub fn with_row_filter(mut self, filter: Option<String>) -> Self {
        self.row_filter = filter;
        self
    }

    /// Read from `relation` (a table, view or CTE name with a `resource`
    /// column) instead of the table named after the view's resource type.
    ///
    /// A host uses this to put its own selection under the view, e.g.
    /// `WITH src AS (<authorized search>) <generated SQL>`, so the view sees
    /// exactly the rows the caller may read. The name is emitted verbatim:
    /// pass a trusted identifier, never user input.
    pub fn with_source(mut self, relation: impl Into<String>) -> Self {
        self.source = Some(relation.into());
        self
    }

    /// Declare a non-repeating, primitive top-level field on validated
    /// PostgreSQL resources. This lets predicates use a B-tree expression
    /// index such as `((resource -> 'gender'))`. Only use this when the
    /// source guarantees that the field never holds an array or JSON null.
    /// The default generator checks scalar cardinality at execution time.
    #[must_use]
    pub fn with_scalar_field(mut self, field: impl Into<String>) -> Self {
        self.scalar_fields.push(field.into());
        self
    }

    /// Generate SQL from a ViewDefinition.
    ///
    /// # Errors
    ///
    /// Returns an error if a FHIRPath selector cannot be parsed or lowered, if a
    /// referenced constant is undefined, or if the view's column shape is
    /// inconsistent across `unionAll` branches.
    pub fn generate(&self, view: &ViewDefinition) -> Result<GeneratedSql, Error> {
        view.validate()?;
        if view.resource.trim().is_empty() {
            return Err(Error::InvalidViewDefinition(
                "ViewDefinition is missing the required `resource`".to_string(),
            ));
        }

        if self.source.is_none() && !crate::view_definition::is_sql_name(&view.resource) {
            return Err(Error::InvalidViewDefinition(
                "resource must be a SQL identifier when used as the source table".to_string(),
            ));
        }
        let constants = build_constants(view)?;
        let table = self
            .source
            .clone()
            .unwrap_or_else(|| view.resource.to_lowercase());
        let ctx0 = format!("{}.resource", self.table_pattern);
        let lower = Lower::new(
            view.resource.clone(),
            constants,
            ctx0.clone(),
            self.dialect,
            &self.scalar_fields,
        );

        // Top-level selects cross-join, exactly like nested selects.
        let plans = lower.siblings(&view.select, &ctx0, vec![Plan::empty()])?;

        if plans.is_empty() || plans.iter().all(|p| p.columns.is_empty()) {
            return Err(Error::InvalidViewDefinition(
                "ViewDefinition produces no columns".to_string(),
            ));
        }

        // Every UNION ALL branch must expose the same ordered column shape.
        let shape: Vec<&str> = plans[0].columns.iter().map(|c| c.name.as_str()).collect();
        for p in &plans[1..] {
            let other: Vec<&str> = p.columns.iter().map(|c| c.name.as_str()).collect();
            if other != shape {
                return Err(Error::InvalidViewDefinition(
                    "unionAll branches have mismatched column shape".to_string(),
                ));
            }
        }

        // Lower top-level `where` filters to booleans over the base resource.
        let mut where_sql = Vec::new();
        for clause in &view.where_ {
            let path = lower.substitute(&clause.path)?;
            let ast = parse_ast(&path).map_err(|e| Error::FhirPath(e.to_string()))?;
            where_sql.push(lower.bool(&ast, &ctx0)?);
        }

        // Identical lateral inputs can be scanned once. Keep distinct
        // expansions separate so empty and outer joins keep their cardinality.
        let sql = if self.dialect == Dialect::Postgres
            && plans.len() > 1
            && !plans[0].joins.is_empty()
            && !self.table_pattern.eq_ignore_ascii_case("_alternatives")
            && plans[1..].iter().all(|p| p.joins == plans[0].joins)
        {
            let names = shape
                .iter()
                .map(|name| quoted_column(name))
                .collect::<Vec<_>>()
                .join(", ");
            let rows = plans
                .iter()
                .map(|plan| {
                    let values = plan
                        .columns
                        .iter()
                        .map(|c| c.expr.as_str())
                        .collect::<Vec<_>>();
                    format!("({})", values.join(", "))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut joins = plans[0].joins.clone();
            joins.push(format!(
                "CROSS JOIN LATERAL (VALUES {rows}) AS _alternatives({names})"
            ));
            self.render_plan(&table, "_alternatives.*", &joins, &where_sql)
        } else {
            plans
                .iter()
                .map(|p| self.render_plan(&table, &p.projection(), &p.joins, &where_sql))
                .collect::<Vec<_>>()
                .join(" UNION ALL ")
        };

        let columns = plans[0]
            .columns
            .iter()
            .map(|c| GeneratedColumn {
                name: c.name.clone(),
                expression: c.expr.clone(),
                alias: c.name.clone(),
                col_type: c.col_type,
                json_scalar: c.json_scalar,
            })
            .collect();

        Ok(GeneratedSql {
            sql,
            columns,
            ctes: Vec::new(),
        })
    }

    fn render_plan(
        &self,
        table: &str,
        projection: &str,
        joins: &[String],
        where_sql: &[String],
    ) -> String {
        let mut sql = format!("SELECT {projection} FROM {table} {}", self.table_pattern);
        for j in joins {
            sql.push(' ');
            sql.push_str(j);
        }
        let mut conds = Vec::new();
        if let Some(f) = &self.row_filter {
            conds.push(f.replace("{base}", &self.table_pattern));
        }
        for w in where_sql {
            conds.push(format!("({w})"));
        }
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql
    }
}

/// A column produced by a plan, with the SQL expression that yields it.
#[derive(Debug, Clone)]
struct PlanColumn {
    name: String,
    expr: String,
    col_type: ColumnType,
    json_scalar: bool,
}

/// One UNION ALL branch: a chain of lateral joins plus its output columns.
#[derive(Debug, Clone)]
struct Plan {
    joins: Vec<String>,
    columns: Vec<PlanColumn>,
}

fn quoted_column(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Plan {
    fn empty() -> Self {
        Self {
            joins: Vec::new(),
            columns: Vec::new(),
        }
    }

    fn projection(&self) -> String {
        self.columns
            .iter()
            .map(|c| format!("{} AS {}", c.expr, quoted_column(&c.name)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    // Siblings share a focus, so lower each sibling once, independently
    // of how many alternatives its predecessors produced.
    fn product(mut left: Vec<Self>, right: Vec<Self>) -> Vec<Self> {
        if right.len() == 1 && left.len() == 1 {
            for child in right {
                left[0].joins.extend(child.joins);
                left[0].columns.extend(child.columns);
            }
            return left;
        }
        let mut out = Vec::new();
        for parent in left {
            for child in &right {
                let mut plan = parent.clone();
                plan.joins.extend_from_slice(&child.joins);
                plan.columns.extend_from_slice(&child.columns);
                out.push(plan);
            }
        }
        out
    }
}

/// Generated SQL with column metadata.
#[derive(Debug, Clone)]
pub struct GeneratedSql {
    /// The generated SQL query.
    pub sql: String,

    /// Column information for the result set.
    pub columns: Vec<GeneratedColumn>,

    /// Common Table Expressions (CTEs) to prepend to the query.
    pub ctes: Vec<String>,
}

/// A generated column with its SQL expression and metadata.
#[derive(Debug, Clone)]
pub struct GeneratedColumn {
    /// Original column name from the ViewDefinition.
    pub name: String,

    /// SQL expression that produces this column's value.
    pub expression: String,

    /// Alias used in the SQL SELECT clause.
    pub alias: String,

    /// Data type of the column.
    pub col_type: ColumnType,

    /// The expression yields the element as a JSON scalar rather than a typed
    /// SQL value: the column declares no `type`, so the value keeps its FHIR
    /// JSON representation (boolean, number or string), as the in-memory
    /// evaluator returns it. `col_type` is then `String`, the spec's default.
    pub json_scalar: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn build_sql(view: serde_json::Value) -> GeneratedSql {
        let v = ViewDefinition::from_json(&view).unwrap();
        SqlGenerator::new().generate(&v).unwrap()
    }

    #[test]
    fn simple_columns() {
        let g = build_sql(json!({
            "resource": "Patient",
            "select": [{ "column": [
                { "name": "id", "path": "id", "type": "id" },
                { "name": "gender", "path": "gender", "type": "code" }
            ] }]
        }));
        assert!(g.sql.contains("FROM patient base"));
        assert!(!g.sql.contains("jsonb_agg"), "{}", g.sql);
        assert!(g.sql.contains("jsonb_array_elements"), "{}", g.sql);
        assert_eq!(g.columns.len(), 2);
        assert_eq!(g.columns[0].name, "id");
    }

    #[test]
    fn postgres_index_predicates_are_scoped_to_their_focus() {
        let view = ViewDefinition::from_json(&json!({
            "resource":"Patient",
            "where":[{"path":"gender = 'female' and active.exists()"}],
            "select":[{"forEach":"contact.where(gender = 'male')",
                       "column":[{"name":"label","path":"gender"}]}]
        }))
        .unwrap();
        let default = SqlGenerator::new().generate(&view).unwrap().sql;
        assert!(default.contains("jsonb_typeof((base.resource -> 'gender'))"));
        let pg = SqlGenerator::new()
            .with_scalar_field("gender")
            .generate(&view)
            .unwrap()
            .sql;
        assert!(pg.contains("(base.resource -> 'gender') = "), "{pg}");
        assert!(pg.contains("base.resource ? 'active'"));
        assert!(
            pg.contains("jsonb_typeof((_w"),
            "nested predicates need their own cardinality check: {pg}"
        );
        let duck = SqlGenerator::new()
            .with_dialect(Dialect::DuckDb)
            .with_scalar_field("gender")
            .generate(&view)
            .unwrap()
            .sql;
        assert!(!duck.contains("jsonb_") && !duck.contains(" ? 'active'"));
    }

    #[test]
    fn inferred_source_requires_a_single_identifier() {
        let view = ViewDefinition::from_json(&json!({
            "resource": "Patient records",
            "select": [{"column":[{"name":"id","path":"id"}]}]
        }))
        .unwrap();
        assert!(SqlGenerator::new().generate(&view).is_err());
    }

    #[test]
    fn with_source_reads_from_the_given_relation() {
        let view = ViewDefinition::from_json(&serde_json::json!({
            "resource": "Patient",
            "select": [{ "column": [{ "name": "id", "path": "id" }] }]
        }))
        .unwrap();
        let g = SqlGenerator::new()
            .with_source("sof_src")
            .with_row_filter(None)
            .generate(&view)
            .unwrap();
        assert!(g.sql.contains("FROM sof_src base"), "{}", g.sql);
        assert!(!g.sql.contains("status"), "{}", g.sql);
    }

    #[test]
    fn collection_column_is_json() {
        let g = build_sql(json!({
            "resource": "Patient",
            "select": [{ "column": [
                { "name": "fam", "path": "name.family", "type": "string", "collection": true }
            ] }]
        }));
        assert_eq!(g.columns[0].col_type, ColumnType::Json);
    }

    #[test]
    fn postgres_shares_only_nested_paths_in_the_same_focus() {
        let query = build_sql(json!({"resource":"Patient","select":[
            {"column":[{"name":"first_name","path":"name.given.first()"},
                       {"name":"names","path":"name.given","collection":true}]},
            {"forEach":"contact","column":[{"name":"last_name","path":"name.given.last()"},
                       {"name":"n","path":"name.given.count()","type":"integer"}]}
        ]}));
        assert_eq!(query.sql.matches("AS items OFFSET 0").count(), 2);
        assert_eq!(query.sql.matches("to_jsonb(ARRAY(").count(), 2);
    }

    #[test]
    fn postgres_only_factors_union_with_shared_joins() {
        let arm = json!({"column":[{"name":"link","path":"linkId"}]});
        let query = build_sql(json!({"resource":"Questionnaire","select":[
            {"repeat":["item"], "unionAll":[arm,arm]}
        ]}));
        assert_eq!(query.sql.matches("WITH RECURSIVE").count(), 1);
        assert!(query.sql.contains("LATERAL (VALUES"));
        let plain =
            build_sql(json!({"resource":"Questionnaire","select":[{"unionAll":[arm,arm]}]}));
        assert_eq!(plain.sql.matches("FROM questionnaire ").count(), 2);
    }

    #[test]
    fn postgres_reuses_branch_traversals_and_nested_parents() {
        let arm =
            json!({"repeat":["item","answer.item"],"column":[{"name":"node","path":"linkId"}]});
        let recursive = build_sql(
            json!({"resource":"QuestionnaireResponse","select":[{"unionAll":[arm,arm]}]}),
        );
        assert_eq!(recursive.sql.matches("WITH RECURSIVE").count(), 1);
        assert!(recursive.sql.contains("LATERAL (VALUES"));
        let names = build_sql(json!({"resource":"Patient","select":[{"column":[
            {"name":"given","path":"contact.name.given.first()"},
            {"name":"family","path":"contact.name.family.last()"},
            {"name":"use_name","path":"contact.name.use.last()"}
        ]}]}));
        assert_eq!(names.sql.matches("AS items OFFSET 0").count(), 1);
        assert_eq!(names.sql.matches("SELECT unnest(").count(), 3);
    }

    #[test]
    fn filtered_navigation_does_not_rebuild_intermediate_json_arrays() {
        let query = build_sql(json!({
            "resource":"Patient",
            "where":[{"path":"contact.telecom.exists(system = 'email')"}],
            "select":[{"forEachOrNull":"contact.where(gender = 'female').telecom.where(system = 'email')",
                       "column":[{"name":"pos","path":"%rowIndex","type":"integer"}]}]
        }));
        assert!(!query.sql.contains("jsonb_agg"));
        assert!(query.sql.contains("LEFT JOIN LATERAL"));
        assert!(query.sql.contains("WITH ORDINALITY"));
        assert!(query.sql.contains("count(*) > 0"));
    }

    #[test]
    fn postgres_reuses_only_matching_filters_and_fuses_extensions() {
        let query = build_sql(json!({"resource":"Patient","select":[{"column":[
            {"name":"a","path":"contact.where(gender = 'female').name.family.first()"},
            {"name":"b","path":"contact.where(gender = 'female').name.family.last()"},
            {"name":"c","path":"contact.where(gender = 'male').name.family.last()"},
            {"name":"d","path":"extension('race').extension('cat').value.ofType(Coding).code.first()"}
        ]}]}));
        assert_eq!(query.sql.matches("'female'").count(), 1);
        assert_eq!(query.sql.matches("'male'").count(), 1);
        assert_eq!(query.sql.matches("AS items OFFSET 0").count(), 1);
        assert!(query.sql.contains("'valueCoding'"));
        assert!(!query.sql.contains("jsonb_agg"));
    }

    #[test]
    fn paired_matches_require_identical_inputs_and_inner_first() {
        let mut view = json!({"resource":"Observation","select":[
            {"column":[{"name":"oid","path":"id"}]},
            {"forEach":"component.where(code.coding.exists(code = 'a')).first()","column":[
                {"name":"av","path":"value.ofType(Quantity).value"},
                {"name":"au","path":"value.ofType(Quantity).unit"}]},
            {"forEach":"component.where(code.coding.exists(code = 'b')).first()","column":[
                {"name":"bv","path":"value.ofType(Quantity).value"},
                {"name":"bu","path":"value.ofType(Quantity).unit"}]}
        ]});
        let sql = build_sql(view.clone()).sql;
        assert_eq!(sql.matches("WITH ORDINALITY").count(), 1);
        assert_eq!(sql.matches("bool_or(").count(), 2);
        assert_eq!(sql.matches("AS items OFFSET 0").count(), 2);
        let other = &mut view["select"][2];
        other["forEach"] = json!("component.where(code.text.exists($this = 'b')).first()");
        assert!(!build_sql(view.clone()).sql.contains("bool_or("));
        let other = &mut view["select"][2];
        other.as_object_mut().unwrap().remove("forEach");
        other["forEachOrNull"] = json!("component.where(code.coding.exists(code = 'b')).first()");
        assert!(!build_sql(view).sql.contains("bool_or("));
    }

    #[test]
    fn union_shape_mismatch_errors() {
        let mismatched = json!({
            "resource": "Patient",
            "select": [{ "unionAll": [
                { "column": [{ "name": "a", "path": "id" }, { "name": "b", "path": "id" }] },
                { "column": [{ "name": "a", "path": "id" }, { "name": "c", "path": "id" }] }
            ] }]
        });
        let v: ViewDefinition = serde_json::from_value(mismatched).unwrap();
        assert!(SqlGenerator::new().generate(&v).is_err());
    }

    #[test]
    fn undefined_constant_errors() {
        let v = ViewDefinition::from_json(&json!({
            "resource": "Patient",
            "select": [{ "forEach": "name.where(use = %missing)",
                "column": [{ "name": "f", "path": "family" }] }]
        }))
        .unwrap();
        assert!(SqlGenerator::new().generate(&v).is_err());
    }

    #[test]
    fn missing_resource_errors() {
        let v = ViewDefinition::from_json(&json!({
            "resource": "",
            "select": [{ "column": [{ "name": "id", "path": "id" }] }]
        }))
        .unwrap();
        assert!(SqlGenerator::new().generate(&v).is_err());
    }
}
