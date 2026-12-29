//! Optional PostgreSQL index advice for top-level ViewDefinition filters.

use std::collections::HashSet;

use octofhir_fhirpath::{BinaryOperator, ExpressionNode, parse_ast};

use super::{Dialect, SqlGenerator, build_constants, substitute_constants};
use crate::{Error, ViewDefinition, view_definition::is_sql_name};

/// Shape of the generated PostgreSQL predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IndexKind {
    /// JSONB equality on a field explicitly declared scalar.
    ScalarEquality,
    /// JSONB key presence, with empty collections and nulls rechecked by the query.
    Presence,
    /// A single B-tree for multiple required scalar equalities.
    CompositeEquality,
}

/// A candidate to review against existing indexes, data distribution and write cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRecommendation {
    /// Predicate that made this index a candidate.
    pub kind: IndexKind,
    /// Case-sensitive top-level property, or comma-separated keys for a
    /// composite index. Use [`Self::fields`] to iterate in index order.
    pub field: String,
    /// Proposed statement for manual review. The generator never executes it.
    pub ddl: String,
    /// When this index may help.
    pub rationale: &'static str,
}

impl IndexRecommendation {
    /// Top-level JSON properties in index order, preserving case.
    pub fn fields(&self) -> impl Iterator<Item = &str> {
        // The analyzer accepts SQL identifiers only, which exclude commas.
        self.field.split(',')
    }
}

impl SqlGenerator {
    /// Suggest PostgreSQL expression indexes for required top-level filters.
    ///
    /// Single-field candidates follow predicate order without duplicate field/kind
    /// pairs. If 2 to 32 distinct fields have required scalar equalities, a
    /// composite alternative follows in first-seen field order.
    /// Custom sources, custom row filters and other dialects return no advice.
    /// The normal SQL generation path does not perform this analysis.
    ///
    /// # Errors
    ///
    /// For supported configurations the view must generate successfully and
    /// its inferred table name must fit PostgreSQL's default 63-byte limit.
    pub fn recommend_indexes(
        &self,
        view: &ViewDefinition,
    ) -> Result<Vec<IndexRecommendation>, Error> {
        if self.dialect != Dialect::Postgres || self.source.is_some() {
            return Ok(Vec::new());
        }
        let live_only = match self.row_filter.as_deref() {
            Some("{base}.status <> 'deleted'") => true,
            None => false,
            Some(_) => return Ok(Vec::new()),
        };
        // Require a valid query, including projections and union branch shapes.
        self.generate(view)?;
        if view.resource.len() > 63 || !is_sql_name(&view.resource) {
            return Err(Error::InvalidViewDefinition(
                "index advice requires a resource table name of at most 63 bytes".into(),
            ));
        }
        let table = view.resource.to_ascii_lowercase();
        let constants = build_constants(view)?;
        let mut seen = HashSet::new();
        let mut advice = Vec::new();
        for clause in &view.where_ {
            let path = substitute_constants(&clause.path, &constants)?;
            let ast = parse_ast(&path).map_err(|e| Error::FhirPath(e.to_string()))?;
            let mut pending: Vec<&ExpressionNode> = vec![&ast];
            while let Some(node) = pending.pop() {
                let (field, kind) = match node {
                    ExpressionNode::Parenthesized(inner) => {
                        pending.push(inner);
                        continue;
                    }
                    ExpressionNode::BinaryOperation(b)
                        if matches!(b.operator, BinaryOperator::And) =>
                    {
                        pending.push(&b.right);
                        pending.push(&b.left);
                        continue;
                    }
                    // Match Lower::scalar_jsonb only for its direct root-field fast path.
                    ExpressionNode::BinaryOperation(b)
                        if matches!(b.operator, BinaryOperator::Equal) =>
                    {
                        match (&*b.left, &*b.right) {
                            (ExpressionNode::Identifier(id), ExpressionNode::Literal(_))
                            | (ExpressionNode::Literal(_), ExpressionNode::Identifier(id))
                                if self.scalar_fields.contains(&id.name) =>
                            {
                                (&id.name, IndexKind::ScalarEquality)
                            }
                            _ => continue,
                        }
                    }
                    ExpressionNode::MethodCall(m)
                        if m.method == "exists"
                            && m.arguments.is_empty()
                            && let ExpressionNode::Identifier(id) = &*m.object =>
                    {
                        (&id.name, IndexKind::Presence)
                    }
                    _ => continue,
                };
                if field != &view.resource
                    && is_sql_name(field)
                    && seen.insert((field.clone(), kind))
                {
                    advice.push(candidate(&table, &[field.as_str()], kind, live_only));
                }
            }
        }
        // Reuse the validated, deduplicated predicates. Avoid suggesting
        // permutations or truncating beyond the default PostgreSQL key limit.
        let keys: Vec<_> = advice
            .iter()
            .filter(|item| item.kind == IndexKind::ScalarEquality)
            .map(|item| item.field.as_str())
            .collect();
        if (2..=32).contains(&keys.len()) {
            advice.push(candidate(
                &table,
                &keys,
                IndexKind::CompositeEquality,
                live_only,
            ));
        }
        Ok(advice)
    }
}

fn candidate(
    table: &str,
    fields: &[&str],
    kind: IndexKind,
    live_only: bool,
) -> IndexRecommendation {
    let mut predicates = Vec::new();
    if live_only {
        predicates.push("status <> 'deleted'".to_owned());
    }
    let expressions = match kind {
        IndexKind::ScalarEquality | IndexKind::CompositeEquality => fields
            .iter()
            .map(|field| format!("(resource -> '{field}')"))
            .collect::<Vec<_>>()
            .join(", "),
        IndexKind::Presence => {
            let key = format!("resource ? '{}'", fields[0]);
            let expression = format!("({key})");
            predicates.push(key);
            expression
        }
    };
    let mut ddl = format!("CREATE INDEX ON \"{table}\" ({expressions})");
    if !predicates.is_empty() {
        ddl.push_str(" WHERE ");
        ddl.push_str(&predicates.join(" AND "));
    }
    ddl.push(';');
    IndexRecommendation {
        kind,
        field: fields.join(","),
        ddl,
        rationale: match kind {
            IndexKind::ScalarEquality => {
                "Consider a JSONB expression index for selective equality on a declared scalar."
            }
            IndexKind::Presence => {
                "Consider a partial index for a rare key. Check existing JSONB GIN coverage first."
            }
            IndexKind::CompositeEquality => {
                "Compare one multicolumn B-tree with separate indexes for frequent combined filters. Review key order and write cost."
            }
        },
    }
}
