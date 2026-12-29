//! Fuse adjacent first-match selectors over the same two navigation paths.
use super::{Dialect, Error, ExpressionNode, Lower, Plan, SelectColumn, parse_ast};

struct FirstMatch<'a> {
    field: &'a str,
    path: &'a ExpressionNode,
    predicate: &'a ExpressionNode,
}

impl<'a> FirstMatch<'a> {
    // field.where(path.exists(predicate)).first()
    fn from_ast(ast: &'a ExpressionNode) -> Option<Self> {
        let ExpressionNode::MethodCall(first) = ast else {
            return None;
        };
        if first.method != "first" || !first.arguments.is_empty() {
            return None;
        }
        let ExpressionNode::MethodCall(filter) = &*first.object else {
            return None;
        };
        let ExpressionNode::Identifier(field) = &*filter.object else {
            return None;
        };
        let [ExpressionNode::MethodCall(exists)] = filter.arguments.as_slice() else {
            return None;
        };
        let [predicate] = exists.arguments.as_slice() else {
            return None;
        };
        if filter.method != "where" || exists.method != "exists" {
            return None;
        }
        Some(Self {
            field: &field.name,
            path: &exists.object,
            predicate,
        })
    }
}

impl Lower<'_> {
    pub(in crate::sql_generator) fn siblings(
        &self,
        mut selects: &[SelectColumn],
        ctx: &str,
        mut plans: Vec<Plan>,
    ) -> Result<Vec<Plan>, Error> {
        while let Some((first, rest)) = selects.split_first() {
            if self.dialect == Dialect::Postgres
                && let Some(second) = rest.first()
                && let Some(pair) = self.paired(first, second, ctx)?
            {
                plans = Plan::product(plans, pair);
                selects = &rest[1..];
            } else {
                plans = Plan::product(plans, self.build_select(first, ctx)?);
                selects = rest;
            }
        }
        Ok(plans)
    }

    fn paired(
        &self,
        left: &SelectColumn,
        right: &SelectColumn,
        ctx: &str,
    ) -> Result<Option<Vec<Plan>>, Error> {
        let (Some(a), Some(b)) = (&left.for_each, &right.for_each) else {
            return Ok(None);
        };
        if !a.contains("first")
            || !b.contains("first")
            || !left.repeat.is_empty()
            || !right.repeat.is_empty()
            || left.for_each_or_null.is_some()
            || right.for_each_or_null.is_some()
        {
            return Ok(None);
        }
        let parse =
            |s: &str| parse_ast(&self.substitute(s)?).map_err(|e| Error::FhirPath(e.to_string()));
        let (a, b) = (parse(a)?, parse(b)?);
        let (Some(x), Some(y)) = (FirstMatch::from_ast(&a), FirstMatch::from_ast(&b)) else {
            return Ok(None);
        };
        let Some(fields) = self.fields(x.path) else {
            return Ok(None);
        };
        if x.field != y.field
            || x.field == self.resource_type
            || Some(fields) != self.fields(y.path)
        {
            return Ok(None);
        }
        let n = self.fresh();
        let parent = format!("_parent{n}");
        let child = format!("_child{n}");
        let pick = format!("_pick{n}");
        let flags = format!("_flags{n}");
        let array = Dialect::property_array(ctx, x.field);
        let parents = self.dialect.elements_ord_table(&array, &parent);
        let Some(path) = self.pg_path(x.path, &format!("{parent}.value"))? else {
            return Ok(None);
        };
        let children = path.rows();
        let pred_a = self.bool(x.predicate, &format!("{child}.value"))?;
        let pred_b = self.bool(y.predicate, &format!("{child}.value"))?;
        // A parent can satisfy both predicates. Fold all child rows before
        // selecting the first parent in source order for each predicate.
        let join = format!(
            "JOIN LATERAL (SELECT \
             (array_agg({parent}.value ORDER BY {parent}.ord) FILTER (WHERE {flags}.a))[1] AS a, \
             (array_agg({parent}.value ORDER BY {parent}.ord) FILTER (WHERE {flags}.b))[1] AS b \
             FROM {parents} CROSS JOIN LATERAL (SELECT bool_or({pred_a}) AS a, bool_or({pred_b}) AS b \
             FROM ({children}) {child}) {flags}) {pick} ON {pick}.a IS NOT NULL AND {pick}.b IS NOT NULL"
        );
        // Each first() contributes exactly one row at index zero, or
        // the inner join drops the resource. Restore the enclosing scope.
        let saved = self.row_idx.replace("0".into());
        let result = (|| {
            let l = self.build_level(left, vec![join], &format!("{pick}.a"))?;
            let r = self.build_level(right, vec![], &format!("{pick}.b"))?;
            Ok(Some(Plan::product(l, r)))
        })();
        self.row_idx.replace(saved);
        result
    }
}
