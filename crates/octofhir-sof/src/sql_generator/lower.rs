//! The AST→SQL lowering engine: turns a parsed FHIRPath expression into a
//! JSONB-collection SQL expression, and builds the per-level row plans.

mod paired;

use std::cell::Cell;
use std::collections::HashMap;

use octofhir_fhirpath::{BinaryOperator, ExpressionNode, LiteralValue, UnaryOperator, parse_ast};

use crate::Error;
use crate::column::ColumnType;
use crate::view_definition::{Column, SelectColumn};

use super::boundary::{
    BoundaryType, boundary_hint, capitalize_first, date_bound, datetime_bound, time_bound,
};
use super::constants::substitute_constants;
use super::ddl::Dialect;
use super::{Plan, PlanColumn};

/// A direct field can already be a JSONB array. A flattened path
/// produces rows, which forEach can enumerate without repacking JSON.
enum PgPath {
    Field(String),
    Rows(String),
}

impl PgPath {
    fn rows(self) -> String {
        match self {
            Self::Field(array) => format!("SELECT jsonb_array_elements({array}) AS value"),
            Self::Rows(rows) => rows,
        }
    }

    fn collection(self) -> String {
        match self {
            Self::Field(array) => array,
            Self::Rows(rows) => format!("to_jsonb(ARRAY({rows}))"),
        }
    }
}

/// The AST→SQL lowering context for a single `generate` call.
pub(super) struct Lower<'a> {
    resource_type: String,
    /// Constant name → FHIRPath literal text, pre-rendered for substitution.
    constants: HashMap<String, String>,
    seq: Cell<usize>,
    /// SQL expression yielding the current `%rowIndex` (0-based). "0" at the top
    /// level; a `forEach`/`forEachOrNull` sets it to `<alias>.ord - 1` for the
    /// duration of that level (saved/restored around each `build_select`).
    row_idx: std::cell::RefCell<String>,
    /// SQL expression yielding the root resource JSONB (e.g. `base.resource`).
    /// Fragment (`#id`) references resolve against its `contained[]`.
    root: String,
    /// Target SQL dialect for the emitted JSON expressions.
    dialect: Dialect,
    scalar_fields: &'a [String],
}

impl<'a> Lower<'a> {
    pub(super) fn new(
        resource_type: String,
        constants: HashMap<String, String>,
        root: String,
        dialect: Dialect,
        scalar_fields: &'a [String],
    ) -> Self {
        Self {
            resource_type,
            constants,
            seq: Cell::new(0),
            row_idx: std::cell::RefCell::new("0".to_string()),
            root,
            dialect,
            scalar_fields,
        }
    }

    fn fresh(&self) -> usize {
        let v = self.seq.get();
        self.seq.set(v + 1);
        v
    }

    /// Build the UNION ALL branches for a select node, given
    /// the current focus item (`ctx`, a JSONB scalar SQL expression).
    pub(super) fn build_select(
        &self,
        select: &SelectColumn,
        ctx: &str,
    ) -> Result<Vec<Plan>, Error> {
        self.same_focus(std::slice::from_ref(select), ctx)
    }

    // Branches with the same traversal can use one alias. Plan rendering
    // still checks all remaining joins before factoring a UNION.
    fn same_focus(&self, branches: &[SelectColumn], ctx: &str) -> Result<Vec<Plan>, Error> {
        let select = &branches[0];
        // `%rowIndex` is scoped to this level: save the enclosing value, restore
        // it before returning so siblings/unionAll branches inherit correctly.
        let saved_ri = self.row_idx.borrow().clone();

        // forEach / forEachOrNull / repeat establish a new focus (and a new
        // %rowIndex) for this level; they are mutually exclusive (sql-expressions).
        let (joins, ctx2): (Vec<String>, String) = if !select.repeat.is_empty() {
            self.repeat_join(&select.repeat, ctx)?
        } else if let Some(p) = &select.for_each {
            self.for_each_join(p, ctx, false)?
        } else if let Some(p) = &select.for_each_or_null {
            self.for_each_join(p, ctx, true)?
        } else {
            (Vec::new(), ctx.to_string())
        };

        let plans = if branches.len() == 1 {
            self.build_level(select, joins, &ctx2)
        } else {
            branches.iter().try_fold(Vec::new(), |mut out, branch| {
                out.extend(self.build_level(branch, joins.clone(), &ctx2)?);
                Ok(out)
            })
        };

        *self.row_idx.borrow_mut() = saved_ri;
        plans
    }

    /// Lower a select's own columns, nested selects and unionAll branches against
    /// an already-established focus and `%rowIndex` (set by the caller).
    fn build_level(
        &self,
        select: &SelectColumn,
        mut joins: Vec<String>,
        ctx2: &str,
    ) -> Result<Vec<Plan>, Error> {
        // This node's own columns, evaluated against the focus.
        let own = self.columns(
            select.column.as_deref().unwrap_or_default(),
            ctx2,
            &mut joins,
        )?;
        let mut plans = self.siblings(
            &select.select,
            ctx2,
            vec![Plan {
                joins,
                columns: own,
            }],
        )?;
        if let Some(branches) = &select.union_all {
            let alternatives = if self.dialect == Dialect::Postgres
                && let Some(first) = branches.first()
                && branches.iter().all(|b| {
                    b.repeat == first.repeat
                        && b.for_each == first.for_each
                        && b.for_each_or_null == first.for_each_or_null
                }) {
                self.same_focus(branches, ctx2)?
            } else {
                let mut out = Vec::new();
                for branch in branches {
                    out.extend(self.build_select(branch, ctx2)?);
                }
                out
            };
            plans = Plan::product(plans, alternatives);
        }
        Ok(plans)
    }

    fn ordered_source(
        &self,
        ast: &ExpressionNode,
        ctx: &str,
        alias: &str,
    ) -> Result<String, Error> {
        Ok(match self.pg_path(ast, ctx)? {
            Some(PgPath::Rows(rows)) => {
                format!("unnest(ARRAY({rows})) WITH ORDINALITY AS {alias}(value, ord)")
            }
            Some(PgPath::Field(array)) => self.dialect.elements_ord_table(&array, alias),
            None => self
                .dialect
                .elements_ord_table(&self.coll(ast, ctx)?, alias),
        })
    }

    fn for_each_join(
        &self,
        path: &str,
        ctx: &str,
        or_null: bool,
    ) -> Result<(Vec<String>, String), Error> {
        let path = self.substitute(path)?;
        let ast = parse_ast(&path).map_err(|e| Error::FhirPath(e.to_string()))?;
        let alias = format!("fe{}", self.fresh());
        // WITH ORDINALITY (or DuckDB's zipped unnest) exposes a 1-based
        // position; %rowIndex is 0-based.
        let src = self.ordered_source(&ast, ctx, &alias)?;
        let join = if or_null {
            format!("LEFT JOIN LATERAL {src} ON true")
        } else {
            format!("CROSS JOIN LATERAL {src}")
        };
        let joins = vec![join];
        // For forEachOrNull, the null row carries %rowIndex = 0 (per spec).
        let ri = if or_null {
            format!("coalesce(({alias}.ord - 1), 0)")
        } else {
            format!("({alias}.ord - 1)")
        };
        *self.row_idx.borrow_mut() = ri;
        Ok((joins, format!("{alias}.value")))
    }

    /// Lower a `repeat` directive to a lateral, recursive traversal. The recursive
    /// CTE re-applies the repeat path(s) to every reached node (the focus itself
    /// excluded). A `pathkey` array of per-level ordinals orders the result in
    /// preorder, and `%rowIndex` is its 0-based position in that flattened list.
    fn repeat_join(&self, paths: &[String], ctx: &str) -> Result<(Vec<String>, String), Error> {
        let asts = paths
            .iter()
            .map(|p| {
                let s = self.substitute(p)?;
                parse_ast(&s).map_err(|e| Error::FhirPath(e.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let n = self.fresh();
        let cte = format!("_rep{n}");
        let alias = format!("rep{n}");
        let base = self.repeat_expand(&asts, ctx)?;
        let step = self.repeat_expand(&asts, &format!("{cte}.value"))?;

        let icast = self.dialect.int_cast();
        // List literal and concat differ: Postgres `ARRAY[k]::bigint[]` / `a || b`;
        // DuckDB `[k]::BIGINT[]` / `list_concat(a, b)`.
        let (path0, path_step) = if matches!(self.dialect, Dialect::DuckDb) {
            (
                format!("[_b{n}.key]::{icast}[]"),
                format!("list_concat({cte}.pathkey, [_s{n}.key])"),
            )
        } else {
            (
                format!("ARRAY[_b{n}.key]::{icast}[]"),
                format!("{cte}.pathkey || _s{n}.key"),
            )
        };
        // DuckDB cannot alias a CTE's columns with `cte(value, pathkey)` AND it
        // needs the recursive subquery shaped slightly differently, but the
        // Postgres form below is also accepted by DuckDB, so share it.
        // The recursive CTE lives inside a LATERAL subquery so its base case can
        // reference the enclosing focus `ctx`.
        let lateral = format!(
            "CROSS JOIN LATERAL (\
             WITH RECURSIVE {cte}(value, pathkey) AS (\
             SELECT _b{n}.value, {path0} FROM ({base}) AS _b{n} \
             UNION ALL \
             SELECT _s{n}.value, {path_step} \
             FROM {cte}, LATERAL ({step}) AS _s{n}) \
             SELECT value, (row_number() OVER (ORDER BY pathkey) - 1)::{icast} AS ridx \
             FROM {cte}) AS {alias}(value, ridx)"
        );
        let joins = vec![lateral];
        *self.row_idx.borrow_mut() = format!("{alias}.ridx");
        Ok((joins, format!("{alias}.value")))
    }

    /// One traversal step: every node reached by applying each repeat path to
    /// `ctx`, tagged with an ordering `key` of `path_rank * 1e9 + element_ord` so
    /// that path order then element order is preserved.
    fn repeat_expand(&self, asts: &[ExpressionNode], ctx: &str) -> Result<String, Error> {
        let icast = self.dialect.int_cast();
        let mut parts = Vec::new();
        for (i, ast) in asts.iter().enumerate() {
            let m = self.fresh();
            let alias = format!("_e{m}");
            let src = self.ordered_source(ast, ctx, &alias)?;
            // Skip set-returning functions on leaves, independently for
            // each path. Never prune an expression that may synthesize rows.
            let guard = if self.dialect == Dialect::Postgres
                && let Some(fields) = self.fields(ast)
                && let Some(head) = fields.last()
            {
                format!(" WHERE {ctx} ? '{}'", head.replace('\'', "''"))
            } else {
                String::new()
            };
            parts.push(format!(
                "SELECT {alias}.value AS value, ({i}::{icast} * 1000000000 + {alias}.ord) AS key \
                 FROM {src}{guard}"
            ));
        }
        Ok(parts.join(" UNION ALL "))
    }

    fn columns(
        &self,
        cols: &[Column],
        ctx: &str,
        joins: &mut Vec<String>,
    ) -> Result<Vec<PlanColumn>, Error> {
        let asts = cols
            .iter()
            .map(|col| {
                parse_ast(&self.substitute(&col.path)?).map_err(|e| Error::FhirPath(e.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut shared = vec![None; cols.len()];
        let mut scalars = if self.dialect == Dialect::Postgres && cols.len() > 1 {
            self.share_paths(&asts, ctx, joins, &mut shared);
            self.share_filters(&asts, ctx, joins, &mut shared)?;
            self.choice_scalars(cols, &asts, ctx, joins)?
        } else {
            HashMap::new()
        };
        cols.iter()
            .zip(asts.iter())
            .zip(shared)
            .enumerate()
            .map(|(i, ((col, ast), value))| {
                self.lower_column(col, ast, ctx, value, scalars.remove(&i))
            })
            .collect()
    }

    fn choice_scalars(
        &self,
        cols: &[Column],
        asts: &[ExpressionNode],
        ctx: &str,
        joins: &mut Vec<String>,
    ) -> Result<HashMap<usize, String>, Error> {
        let mut choices = std::collections::BTreeMap::new();
        for (i, (ast, col)) in asts.iter().zip(cols).enumerate() {
            if col.collection.unwrap_or(false) {
                continue;
            }
            let ExpressionNode::PropertyAccess(leaf) = ast else {
                continue;
            };
            let ExpressionNode::MethodCall(choice) = &*leaf.object else {
                continue;
            };
            let ExpressionNode::Identifier(base) = &*choice.object else {
                continue;
            };
            if choice.method != "ofType"
                || choice.arguments.len() != 1
                || base.name == self.resource_type
            {
                continue;
            }
            let suffix = capitalize_first(&self.type_name(&choice.arguments[0])?);
            choices
                .entry(format!("{}{suffix}", base.name))
                .or_insert_with(Vec::new)
                .push((i, leaf.property.as_str()));
        }
        let mut scalars = HashMap::new();
        // Bind a repeated choice parent once for all of its scalar leaves.
        // A scalar subquery still rejects multiple values, even for a
        // repeated choice field or a repeating child.
        for (field, uses) in choices {
            if uses.len() < 2 {
                continue;
            }
            let items = self.bind_items(joins, &Dialect::property_array(ctx, &field));
            for (i, leaf) in uses {
                let values = Dialect::property_array("_choice.item", leaf);
                let scalar = format!(
                    "(SELECT jsonb_array_elements({values}) \
                     FROM jsonb_array_elements({items}) AS _choice(item))"
                );
                scalars.insert(i, scalar);
            }
        }
        Ok(scalars)
    }

    fn projection_input(ast: &ExpressionNode) -> (&ExpressionNode, Option<&str>) {
        match ast {
            ExpressionNode::MethodCall(m)
                if m.arguments.is_empty()
                    && matches!(
                        m.method.as_str(),
                        "first" | "last" | "count" | "exists" | "empty"
                    ) =>
            {
                (&m.object, Some(m.method.as_str()))
            }
            _ => (ast, None),
        }
    }

    // Compare parsed expressions only within this focus. Preserve literals,
    // predicate arguments and row-index scope; never group by rendered SQL.
    fn share_filters(
        &self,
        asts: &[ExpressionNode],
        ctx: &str,
        joins: &mut Vec<String>,
        shared: &mut [Option<String>],
    ) -> Result<(), Error> {
        struct Group<'a> {
            filter: &'a ExpressionNode,
            uses: Vec<(usize, Vec<&'a str>)>,
        }
        let mut groups: Vec<Group<'_>> = Vec::new();
        for (i, ast) in asts.iter().enumerate() {
            let (mut node, _) = Self::projection_input(ast);
            let mut fields = Vec::new();
            while let ExpressionNode::PropertyAccess(p) = node {
                fields.push(p.property.as_str());
                node = &p.object;
            }
            if !matches!(node, ExpressionNode::MethodCall(m) if m.method == "where")
                && !matches!(node, ExpressionNode::Filter(_))
            {
                continue;
            }
            if let Some(group) = groups.iter_mut().find(|group| group.filter == node) {
                group.uses.push((i, fields));
            } else {
                groups.push(Group {
                    filter: node,
                    uses: vec![(i, fields)],
                });
            }
        }
        for Group { filter, uses } in groups {
            if uses.len() < 2 {
                continue;
            }
            let Some(path) = self.pg_path(filter, ctx)? else {
                continue;
            };
            let mut outputs = std::collections::BTreeMap::<_, Vec<usize>>::new();
            for (i, fields) in uses {
                outputs.entry(fields).or_default().push(i);
            }
            // Cache the entire projection if the suffix is also shared.
            // Otherwise only the matching parent rows need to be retained.
            let mut rows = path.rows();
            if outputs.len() > 1 {
                let array = self.bind_items(joins, &format!("ARRAY({rows})"));
                rows = format!("SELECT unnest({array}) AS value");
            }
            for (fields, consumers) in outputs {
                let mut items = PgPath::Rows(self.expand_rows(rows.clone(), &fields)).collection();
                if consumers.len() > 1 {
                    items = self.bind_items(joins, &items);
                }
                for i in consumers {
                    shared[i] = Some(items.clone());
                }
            }
        }
        Ok(())
    }

    // Group by complete navigation first. Several consumers of one
    // navigation count as only one use of its parent.
    fn share_paths(
        &self,
        asts: &[ExpressionNode],
        ctx: &str,
        joins: &mut Vec<String>,
        shared: &mut [Option<String>],
    ) {
        let mut paths = std::collections::BTreeMap::<Vec<&str>, Vec<usize>>::new();
        for (i, ast) in asts.iter().enumerate() {
            let (path, _) = Self::projection_input(ast);
            if matches!(path, ExpressionNode::PropertyAccess(_))
                && let Some(fields) = self.fields(path)
                && fields.len() > 1
            {
                paths.entry(fields).or_default().push(i);
            }
        }
        // Fields are stored leaf first. Cache only multi-step parents
        // consumed by different leaves, as a native PostgreSQL jsonb[].
        let mut parents = HashMap::new();
        for fields in paths.keys().filter(|p| p.len() > 2) {
            *parents.entry(&fields[1..]).or_insert(0usize) += 1;
        }
        let mut cached = HashMap::new();
        for (fields, consumers) in &paths {
            let parent = &fields[1..];
            let items = if parents.get(parent).is_some_and(|n| *n > 1) {
                let array = cached.entry(parent).or_insert_with(|| {
                    let (head, tail) = parent.split_last().expect("multi-step parent");
                    let rows = self.navigation_rows(ctx, head, tail);
                    self.bind_items(joins, &format!("ARRAY({rows})"))
                });
                PgPath::Rows(
                    self.expand_rows(format!("SELECT unnest({array}) AS value"), &fields[..1]),
                )
                .collection()
            } else if consumers.len() > 1 {
                let (head, tail) = fields.split_last().expect("nested property");
                self.pg_navigation(ctx, head, tail).collection()
            } else {
                continue;
            };
            let value = if consumers.len() > 1 {
                self.bind_items(joins, &items)
            } else {
                items
            };
            for &i in consumers {
                shared[i] = Some(value.clone());
            }
        }
    }

    fn bind_items(&self, joins: &mut Vec<String>, items: &str) -> String {
        let mut alias = format!("_shared{}", self.fresh());
        if self.root.eq_ignore_ascii_case(&format!("{alias}.resource")) {
            alias = format!("_shared{}", self.fresh());
        }
        // OFFSET 0 keeps PostgreSQL from duplicating the projection.
        joins.push(format!(
            "CROSS JOIN LATERAL (SELECT {items} AS items OFFSET 0) AS {alias}"
        ));
        format!("{alias}.items")
    }

    fn lower_column(
        &self,
        col: &Column,
        ast: &ExpressionNode,
        ctx: &str,
        shared: Option<String>,
        scalar: Option<String>,
    ) -> Result<PlanColumn, Error> {
        let collection = col.collection.unwrap_or(false);
        // An `ansi/type` tag explicitly overrides the inferred column type.
        let declared = crate::eval::ansi_type_tag(col)
            .map(ColumnType::from_ansi_type)
            .or_else(|| col.col_type.as_deref().map(ColumnType::from_fhir_type));

        // A single property starts at one focus. Avoid turning that focus
        // into a collection and aggregating it just to unwrap it again.
        if !collection
            && let Some(value) = match (&shared, ast) {
                (Some(items), ExpressionNode::MethodCall(m))
                    if matches!(m.method.as_str(), "first" | "last") =>
                {
                    let index = if m.method == "first" { 0 } else { -1 };
                    Some(format!("({items} -> {index})"))
                }
                (Some(_), _) => None,
                (None, _) if scalar.is_some() => scalar,
                (None, _) => self.direct_scalar(ast, ctx)?,
            }
        {
            return Ok(PlanColumn {
                name: col.name.clone(),
                expr: self.cast_scalar(&value, declared.unwrap_or(ColumnType::Json)),
                col_type: declared.unwrap_or(ColumnType::String),
                json_scalar: declared.is_none(),
            });
        }
        let coll = match shared {
            Some(items) => match Self::projection_input(ast).1 {
                Some(method) => self.apply_on_coll(method, &items, &[], ctx)?,
                None => items,
            },
            None => self.coll(ast, ctx)?,
        };
        let (expr, col_type, json_scalar) = match (collection, declared) {
            (true, _) => (coll, ColumnType::Json, false),
            (false, Some(ty)) => (self.scalar_col(&coll, ty), ty, false),
            // No declared type: the element as its FHIR JSON scalar, the same
            // value the in-memory evaluator yields.
            (false, None) => (
                self.scalar_col(&coll, ColumnType::Json),
                ColumnType::String,
                true,
            ),
        };
        Ok(PlanColumn {
            name: col.name.clone(),
            expr,
            col_type,
            json_scalar,
        })
    }

    /// Avoid expanding a known singleton into rows and back. Leave
    /// collection columns and expressions of unknown cardinality alone.
    fn direct_scalar(&self, node: &ExpressionNode, ctx: &str) -> Result<Option<String>, Error> {
        Ok(match node {
            ExpressionNode::Identifier(field) if field.name != self.resource_type => {
                self.dialect.scalar_property(ctx, &field.name)
            }
            ExpressionNode::Variable(v) if self.dialect == Dialect::Postgres => {
                match v.name.as_str() {
                    "this" | "$this" => Some(format!("COALESCE({ctx}, 'null'::jsonb)")),
                    "rowIndex" => Some(format!("to_jsonb(({})::bigint)", self.row_idx.borrow())),
                    _ => None,
                }
            }
            ExpressionNode::MethodCall(m)
                if self.dialect == Dialect::Postgres
                    && m.arguments.is_empty()
                    && matches!(m.method.as_str(), "first" | "last") =>
            {
                let index = if m.method == "first" { 0 } else { -1 };
                let coll = self.coll(&m.object, ctx)?;
                Some(format!("(({coll}) -> {index})"))
            }
            _ => None,
        })
    }

    /// Extract a single value from a collection, applying the column's type cast.
    /// A collection of more than one element raises an error (the spec's
    /// "expected a single value" case for non-collection columns).
    fn scalar_col(&self, coll: &str, ty: ColumnType) -> String {
        let inner = self.cast_scalar("_e", ty);
        let n = self.fresh();
        let src = self.dialect.elements_table(coll, &format!("_c{n}"), "_e");
        format!("(SELECT {inner} FROM {src})")
    }

    fn cast_scalar(&self, value: &str, ty: ColumnType) -> String {
        let txt = self.dialect.scalar_text(value);
        match ty {
            ColumnType::Integer | ColumnType::Integer64 => {
                format!("{txt}::{}", self.dialect.int_cast())
            }
            ColumnType::Decimal => format!("{txt}::{}", self.dialect.num_cast()),
            ColumnType::Boolean => format!("{txt}::{}", self.dialect.bool_cast()),
            ColumnType::Json => value.to_owned(),
            _ => txt,
        }
    }

    /// Pure navigation in reverse order, excluding the resource qualifier.
    fn fields<'b>(&self, node: &'b ExpressionNode) -> Option<Vec<&'b str>> {
        let mut fields = Vec::new();
        let mut current = node;
        while let ExpressionNode::PropertyAccess(p) = current {
            fields.push(p.property.as_str());
            current = &p.object;
        }
        let ExpressionNode::Identifier(head) = current else {
            return None;
        };
        if head.name != self.resource_type {
            fields.push(&head.name);
        }
        (!fields.is_empty()).then_some(fields)
    }

    /// Keep filtered navigation as rows. Expand the next property only
    /// after the parent predicate has run. Other methods use normal lowering.
    fn pg_path(&self, node: &ExpressionNode, ctx: &str) -> Result<Option<PgPath>, Error> {
        if self.dialect != Dialect::Postgres {
            return Ok(None);
        }
        let mut current = node;
        let mut steps = Vec::new();
        enum Step<'b> {
            Field(std::borrow::Cow<'b, str>),
            Filter(&'b ExpressionNode),
            Extension(String),
            Reference(Option<&'b ExpressionNode>),
        }
        let first = loop {
            match current {
                ExpressionNode::Identifier(head) if head.name != self.resource_type => {
                    break head.name.as_str().into();
                }
                ExpressionNode::Identifier(_) => {
                    let Some(Step::Field(field)) = steps.pop() else {
                        return Ok(None);
                    };
                    break field;
                }
                ExpressionNode::PropertyAccess(p) => {
                    steps.push(Step::Field(p.property.as_str().into()));
                    current = &p.object;
                }
                ExpressionNode::FunctionCall(f)
                    if f.name == "extension" && f.arguments.len() == 1 =>
                {
                    steps.push(Step::Extension(self.string_text(f.arguments.first())?));
                    break "extension".into();
                }
                ExpressionNode::MethodCall(m)
                    if m.method == "extension" && m.arguments.len() == 1 =>
                {
                    steps.push(Step::Extension(self.string_text(m.arguments.first())?));
                    steps.push(Step::Field("extension".into()));
                    current = &m.object;
                }
                ExpressionNode::MethodCall(m) if m.method == "ofType" && m.arguments.len() == 1 => {
                    let suffix = capitalize_first(&self.type_name(&m.arguments[0])?);
                    match &*m.object {
                        ExpressionNode::Identifier(id) if id.name != self.resource_type => {
                            break format!("{}{suffix}", id.name).into();
                        }
                        ExpressionNode::PropertyAccess(p) => {
                            steps.push(Step::Field(format!("{}{suffix}", p.property).into()));
                            current = &p.object;
                        }
                        _ => return Ok(None),
                    }
                }
                ExpressionNode::MethodCall(m)
                    if m.method == "getReferenceKey" && m.arguments.len() <= 1 =>
                {
                    steps.push(Step::Reference(m.arguments.first()));
                    current = &m.object;
                }
                ExpressionNode::MethodCall(m) if m.method == "where" && m.arguments.len() == 1 => {
                    steps.push(Step::Filter(&m.arguments[0]));
                    current = &m.object;
                }
                ExpressionNode::Filter(f) => {
                    steps.push(Step::Filter(&f.condition));
                    current = &f.base;
                }
                _ => return Ok(None),
            }
        };
        let path = PgPath::Field(Dialect::property_array(ctx, &first));
        if steps.is_empty() {
            return Ok(Some(path));
        }
        let mut rows = path.rows();
        for step in steps.into_iter().rev() {
            rows = match step {
                Step::Field(field) => self.expand_rows(rows, &[&field]),
                Step::Extension(url) => {
                    let alias = format!("_ext{}", self.fresh());
                    format!(
                        "SELECT {alias}.value FROM ({rows}) {alias} WHERE {alias}.value ->> 'url' = {}",
                        sql_string(&url)
                    )
                }
                Step::Reference(ty) => self.reference_rows(&format!("({rows})"), ty)?,

                Step::Filter(condition) => self.filter_rows(rows, condition)?,
            };
        }
        Ok(Some(PgPath::Rows(rows)))
    }

    fn filter_rows(&self, rows: String, condition: &ExpressionNode) -> Result<String, Error> {
        let alias = format!("_w{}", self.fresh());
        let pred = self.bool(condition, &format!("{alias}.value"))?;
        // Keep chained predicates in order. Later filters may assume a
        // singleton or a valid cast only on the surviving rows.
        Ok(format!(
            "SELECT {alias}.value FROM ({rows}) {alias} WHERE {pred} OFFSET 0"
        ))
    }

    fn pg_measure(
        &self,
        object: &ExpressionNode,
        name: &str,
        args: &[ExpressionNode],
        ctx: &str,
    ) -> Result<Option<String>, Error> {
        if !matches!(
            (name, args),
            ("count" | "empty" | "exists", []) | ("exists", [_])
        ) {
            return Ok(None);
        }
        let Some(path) = self.pg_path(object, ctx)? else {
            return Ok(None);
        };
        if matches!(path, PgPath::Field(_)) && args.is_empty() {
            return Ok(None);
        }
        let mut rows = path.rows();
        if let [condition] = args {
            rows = self.filter_rows(rows, condition)?;
        }
        // Consume every predicate so a later cardinality error remains
        // observable even if an earlier element matched.
        let op = match name {
            "exists" => " > 0",
            "empty" => " = 0",
            _ => "",
        };
        Ok(Some(format!(
            "(SELECT count(*){op} FROM ({rows}) _matches)"
        )))
    }

    fn pg_navigation(&self, ctx: &str, first: &str, fields: &[&str]) -> PgPath {
        if fields.is_empty() {
            return PgPath::Field(Dialect::property_array(ctx, first));
        }
        PgPath::Rows(self.navigation_rows(ctx, first, fields))
    }

    fn navigation_rows(&self, ctx: &str, first: &str, fields: &[&str]) -> String {
        let array = Dialect::property_array(ctx, first);
        let rows = format!("SELECT jsonb_array_elements({array}) AS value");
        self.expand_rows(rows, fields)
    }

    fn expand_rows(&self, mut rows: String, fields: &[&str]) -> String {
        for field in fields.iter().rev() {
            let alias = format!("_path{}", self.fresh());
            let array = Dialect::property_array(&format!("{alias}.value"), field);
            rows = format!("SELECT jsonb_array_elements({array}) AS value FROM ({rows}) {alias}");
        }
        rows
    }

    // --- Collection lowering: every node evaluates to a JSONB array. ---

    fn coll(&self, node: &ExpressionNode, ctx: &str) -> Result<String, Error> {
        if let Some(path) = self.pg_path(node, ctx)? {
            return Ok(path.collection());
        }
        match node {
            ExpressionNode::Literal(l) => {
                Ok(self.dialect.build_array1(&self.literal_jsonb(&l.value)?))
            }
            ExpressionNode::Identifier(n) => {
                if n.name == self.resource_type {
                    Ok(self.dialect.build_array1(ctx))
                } else {
                    Ok(self.nav(&self.dialect.build_array1(ctx), &n.name))
                }
            }
            ExpressionNode::Variable(v) => {
                if v.name == "this" || v.name == "$this" {
                    Ok(self.dialect.build_array1(ctx))
                } else if v.name == "rowIndex" {
                    let ri = self.row_idx.borrow();
                    let icast = self.dialect.int_cast();
                    Ok(self
                        .dialect
                        .build_array1(&self.dialect.to_json_scalar(&format!("({ri})::{icast}"))))
                } else {
                    Err(Error::InvalidPath(format!(
                        "unsupported variable ${}",
                        v.name
                    )))
                }
            }
            ExpressionNode::PropertyAccess(p) => {
                let base = self.coll(&p.object, ctx)?;
                Ok(self.nav(&base, &p.property))
            }
            ExpressionNode::IndexAccess(i) => {
                let base = self.coll(&i.object, ctx)?;
                let idx = self.int_literal(&i.index)?;
                Ok(self.index(&base, idx))
            }
            ExpressionNode::MethodCall(m) => self.method(&m.object, &m.method, &m.arguments, ctx),
            ExpressionNode::FunctionCall(f) => self.func_root(&f.name, &f.arguments, ctx),
            ExpressionNode::Filter(fl) => {
                let base = self.coll(&fl.base, ctx)?;
                self.where_fn(&base, &fl.condition)
            }
            ExpressionNode::Union(u) => {
                let l = self.coll(&u.left, ctx)?;
                let r = self.coll(&u.right, ctx)?;
                let n = self.fresh();
                let la = self.dialect.elements_table(&l, &format!("_ua{n}"), "_v");
                let ra = self.dialect.elements_table(&r, &format!("_ub{n}"), "_v");
                Ok(format!(
                    "(SELECT {} FROM (SELECT _v FROM {la} UNION ALL SELECT _v FROM {ra}) AS _uu{n})",
                    self.dialect.agg("_v")
                ))
            }
            ExpressionNode::Parenthesized(e) => self.coll(e, ctx),
            ExpressionNode::TypeCast(c) => self.coll(&c.expression, ctx),
            ExpressionNode::BinaryOperation(_) | ExpressionNode::UnaryOperation(_) => {
                Ok(self.dialect.build_array1(&self.value_jsonb(node, ctx)?))
            }
            ExpressionNode::Collection(c) => {
                let mut parts = Vec::new();
                for e in &c.elements {
                    parts.push(self.coll(e, ctx)?);
                }
                if parts.is_empty() {
                    return Ok(self.dialect.empty_array().to_string());
                }
                let n = self.fresh();
                let froms: Vec<String> = parts
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let src = self.dialect.elements_table(p, &format!("_cl{n}_{i}"), "_v");
                        format!("SELECT _v FROM {src}")
                    })
                    .collect();
                Ok(format!(
                    "(SELECT {} FROM ({}) AS _clu{n})",
                    self.dialect.agg("_v"),
                    froms.join(" UNION ALL ")
                ))
            }
            other => Err(Error::InvalidPath(format!(
                "unsupported FHIRPath expression: {}",
                other.node_type()
            ))),
        }
    }

    /// JSONB navigation that flattens collections: for every item in `coll`,
    /// take `item->prop`, unwrapping arrays into the result.
    fn nav(&self, coll: &str, prop: &str) -> String {
        let p = prop.replace('\'', "''");
        let n = self.fresh();
        if matches!(self.dialect, Dialect::DuckDb) {
            // A 3-branch CASE with an empty `[]::JSON[]` middle branch fails to
            // type-check in DuckDB; use a 2-branch CASE and filter NULL/JSON-null
            // in the outer WHERE instead.
            let item = format!("_item{n}");
            let v = format!("_v{n}");
            let outer = self.dialect.elements_table(coll, &format!("_i{n}"), &item);
            let is_arr = self.dialect.is_array(&format!("{item} -> '{p}'"));
            let not_null = self.dialect.is_json_null(&v);
            format!(
                "(SELECT {agg} FROM (\
                   SELECT unnest(CASE \
                     WHEN {is_arr} THEN json_extract({item}, '$.{p}[*]') \
                     ELSE [{item} -> '{p}'] \
                   END) AS {v} \
                   FROM {outer} \
                 ) AS _nav{n} WHERE {v} IS NOT NULL AND NOT ({not_null}))",
                agg = self.dialect.agg(&v),
            )
        } else {
            let item = "_item";
            let inner = format!(
                "CASE \
                   WHEN {is_arr} THEN {item} -> '{p}' \
                   WHEN {item} -> '{p}' IS NULL THEN {empty} \
                   WHEN {is_null} THEN {empty} \
                   ELSE {one} \
                 END",
                is_arr = self.dialect.is_array(&format!("{item} -> '{p}'")),
                is_null = self.dialect.is_json_null(&format!("{item} -> '{p}'")),
                empty = self.dialect.empty_array(),
                one = self.dialect.build_array1(&format!("{item} -> '{p}'")),
            );
            let outer = self.dialect.elements_table(coll, "_i", item);
            format!(
                "(SELECT {agg} \
                 FROM {outer} \
                 CROSS JOIN LATERAL jsonb_array_elements({inner}) AS _j(_v))",
                agg = self.dialect.agg("_v"),
            )
        }
    }

    fn index(&self, coll: &str, n: i64) -> String {
        // Parenthesise the `->` access: DuckDB binds `->` looser than `IS NULL`,
        // so `x -> n IS NULL` would parse as `x -> (n IS NULL)`.
        let at = format!("(({coll}) -> {n})");
        format!(
            "(CASE WHEN {at} IS NULL THEN {empty} ELSE {one} END)",
            empty = self.dialect.empty_array(),
            one = self.dialect.build_array1(&at),
        )
    }

    /// A function applied to the current context (`name(...)` with no object).
    fn func_root(&self, name: &str, args: &[ExpressionNode], ctx: &str) -> Result<String, Error> {
        let seed = self.dialect.build_array1(ctx);
        self.apply_on_coll(name, &seed, args, ctx)
    }

    /// A method call `object.name(args)`.
    fn method(
        &self,
        object: &ExpressionNode,
        name: &str,
        args: &[ExpressionNode],
        ctx: &str,
    ) -> Result<String, Error> {
        if let Some(value) = self.pg_measure(object, name, args, ctx)? {
            return Ok(self
                .dialect
                .build_array1(&self.dialect.to_json_scalar(&value)));
        }
        match name {
            "ofType" => self.of_type(object, args.first(), ctx),
            "not" => Ok(self.dialect.build_array1(
                &self
                    .dialect
                    .to_json_scalar(&format!("NOT ({})", self.bool(object, ctx)?)),
            )),
            // Math on a value of a statically known numeric type: the input's
            // type is not known otherwise (abs() of a Quantity is a Quantity).
            "abs" | "ceiling" | "floor" | "truncate" => match self.numeric_type(object) {
                Some(numeric) => {
                    let oc = self.coll(object, ctx)?;
                    self.math_fn(name, numeric, &oc)
                }
                None => Err(Error::InvalidPath(format!(
                    "{name}() on a value of unknown type is evaluated in memory"
                ))),
            },
            "lowBoundary" | "highBoundary" => {
                let hint = boundary_hint(object);
                let oc = self.coll(object, ctx)?;
                Ok(self.boundary(&oc, name == "lowBoundary", hint))
            }
            _ => {
                let oc = self.coll(object, ctx)?;
                self.apply_on_coll(name, &oc, args, ctx)
            }
        }
    }

    /// Functions whose result depends only on the object collection.
    fn apply_on_coll(
        &self,
        name: &str,
        coll: &str,
        args: &[ExpressionNode],
        _ctx: &str,
    ) -> Result<String, Error> {
        match name {
            "first" | "single" => Ok(self.index(coll, 0)),
            "last" => Ok(self.index(coll, -1)),
            "where" => {
                let cond = args
                    .first()
                    .ok_or_else(|| Error::InvalidPath("where() requires an argument".into()))?;
                self.where_fn(coll, cond)
            }
            "exists" => {
                let base = match args.first() {
                    Some(cond) => self.where_fn(coll, cond)?,
                    None => coll.to_string(),
                };
                Ok(self.dialect.build_array1(
                    &self
                        .dialect
                        .to_json_scalar(&format!("{} > 0", self.dialect.array_length(&base))),
                ))
            }
            "empty" => Ok(self.dialect.build_array1(
                &self
                    .dialect
                    .to_json_scalar(&format!("{} = 0", self.dialect.array_length(coll))),
            )),
            "count" => Ok(self.dialect.build_array1(
                &self
                    .dialect
                    .to_json_scalar(&self.dialect.array_length(coll)),
            )),
            "join" => self.join_fn(coll, args),
            "extension" => {
                let url = self.string_text(args.first())?;
                self.extension_fn(coll, &url)
            }
            "getReferenceKey" => self.reference_key(coll, args.first()),
            "getResourceKey" => self.resource_key(coll),
            "lowBoundary" => Ok(self.boundary(coll, true, BoundaryType::Unknown)),
            "highBoundary" => Ok(self.boundary(coll, false, BoundaryType::Unknown)),
            "toString" => Ok(coll.to_string()),
            // String manipulation (FHIRPath §1.5.6/§1.5.7). The input is one
            // string; empty in, empty out.
            "upper" => Ok(self.string_fn(coll, |t| format!("upper({t})"))),
            "lower" => Ok(self.string_fn(coll, |t| format!("lower({t})"))),
            "length" => Ok(self.string_fn(coll, |t| format!("length({t})"))),
            "trim" => Ok(self.string_fn(coll, |t| {
                format!("regexp_replace({t}, {}, '', 'g')", sql_string(r"^\s+|\s+$"))
            })),
            "startsWith" => {
                let prefix = sql_string(&self.string_arg(name, args, 0)?);
                Ok(self.string_fn(coll, |t| format!("starts_with({t}, {prefix})")))
            }
            "endsWith" => {
                let suffix = sql_string(&self.string_arg(name, args, 0)?);
                Ok(self.string_fn(coll, |t| {
                    format!("(length({suffix}) = 0 OR right({t}, length({suffix})) = {suffix})")
                }))
            }
            "contains" => {
                let part = sql_string(&self.string_arg(name, args, 0)?);
                Ok(self.string_fn(coll, |t| format!("(strpos({t}, {part}) > 0)")))
            }
            "indexOf" => {
                let part = sql_string(&self.string_arg(name, args, 0)?);
                Ok(self.string_fn(coll, |t| format!("(strpos({t}, {part}) - 1)")))
            }
            "substring" => self.substring_fn(coll, args),
            "replace" => {
                let pattern = self.string_arg(name, args, 0)?;
                // An empty pattern inserts the substitution around every
                // character, which SQL replace() does not: in-memory only.
                if pattern.is_empty() {
                    return Err(Error::InvalidPath(
                        "replace() with an empty pattern is evaluated in memory".into(),
                    ));
                }
                let pattern = sql_string(&pattern);
                let with = sql_string(&self.string_arg(name, args, 1)?);
                Ok(self.string_fn(coll, |t| format!("replace({t}, {pattern}, {with})")))
            }
            "iif" => self.iif_fn(coll, args),
            "select" => self.select_fn(coll, args),
            "all" => {
                let cond = args
                    .first()
                    .ok_or_else(|| Error::InvalidPath("all() requires an argument".into()))?;
                self.all_fn(coll, cond)
            }
            "skip" => {
                let n = self.int_arg(name, args)?;
                Ok(self.ordinal_slice(coll, &format!("ord > {n}")))
            }
            "take" => {
                let n = self.int_arg(name, args)?;
                Ok(self.ordinal_slice(coll, &format!("ord <= {n}")))
            }
            "tail" => Ok(self.ordinal_slice(coll, "ord > 1")),
            "distinct" => Ok(self.distinct_fn(coll)),
            other => Err(Error::InvalidPath(format!(
                "unsupported function {other}()"
            ))),
        }
    }

    /// `integer` or `decimal` when `node` is `….ofType(integer|decimal)`.
    fn numeric_type(&self, node: &ExpressionNode) -> Option<&'static str> {
        match node {
            ExpressionNode::MethodCall(m) if m.method == "ofType" => {
                match m
                    .arguments
                    .first()
                    .and_then(|t| self.type_name(t).ok())?
                    .as_str()
                {
                    "integer" | "Integer" => Some("integer"),
                    "decimal" | "Decimal" => Some("decimal"),
                    _ => None,
                }
            }
            ExpressionNode::Parenthesized(e) => self.numeric_type(e),
            _ => None,
        }
    }

    /// `abs()`, `ceiling()`, `floor()`, `truncate()` (FHIRPath §1.5.8) of the
    /// single number in `coll`. The last three return an Integer; `abs()` of
    /// a decimal keeps its scale, which only the in-memory engine renders as
    /// written, so it is lowered for integers only.
    fn math_fn(&self, name: &str, numeric: &str, coll: &str) -> Result<String, Error> {
        let int = self.dialect.int_cast();
        let num = self.dialect.num_cast();
        match (name, numeric) {
            ("abs", "integer") => Ok(self.string_fn(coll, |t| format!("abs(({t})::{int})"))),
            ("abs", _) => Err(Error::InvalidPath(
                "abs() of a decimal is evaluated in memory".into(),
            )),
            ("ceiling", _) => Ok(self.string_fn(coll, |t| format!("(ceil(({t})::{num}))::{int}"))),
            ("floor", _) => Ok(self.string_fn(coll, |t| format!("(floor(({t})::{num}))::{int}"))),
            _ => Ok(self.string_fn(coll, |t| format!("(trunc(({t})::{num}))::{int}"))),
        }
    }

    /// The single item of `coll` as a JSON value: NULL when `coll` is empty;
    /// more than one item is an error (the FHIRPath singleton rule), raised
    /// by the database as a subquery returning several rows.
    fn single(&self, coll: &str) -> String {
        let n = self.fresh();
        let src = self.dialect.elements_table(coll, &format!("_sg{n}"), "_e");
        format!("(SELECT _sg{n}._e FROM {src})")
    }

    /// `f` applied to the single string item of `coll`, as a one-item
    /// collection; an empty input, or a NULL result, is the empty collection.
    fn string_fn(&self, coll: &str, f: impl Fn(&str) -> String) -> String {
        let n = self.fresh();
        let text = self.dialect.scalar_text(&self.single(coll));
        format!(
            "(SELECT CASE WHEN _r IS NULL THEN {empty} ELSE {one} END FROM (SELECT {value} AS _r) AS _sf{n})",
            empty = self.dialect.empty_array(),
            one = self
                .dialect
                .build_array1(&self.dialect.to_json_scalar("_r")),
            value = f(&text),
        )
    }

    /// `substring(start [, length])`: 0-based; a start outside the string is
    /// empty, a missing or overlong length runs to the end (FHIRPath §1.5.6.3).
    fn substring_fn(&self, coll: &str, args: &[ExpressionNode]) -> Result<String, Error> {
        let start = args
            .first()
            .ok_or_else(|| Error::InvalidPath("substring() requires a start".into()))
            .and_then(|arg| self.int_literal(arg))?;
        let length = args.get(1).map(|arg| self.int_literal(arg)).transpose()?;
        Ok(self.string_fn(coll, |t| match length {
            Some(len) if len < 0 => "NULL".to_string(),
            Some(len) => format!(
                "CASE WHEN {start} < 0 OR {start} >= length({t}) THEN NULL \
                 ELSE substr({t}, {s}, {len}) END",
                s = start + 1
            ),
            None => format!(
                "CASE WHEN {start} < 0 OR {start} >= length({t}) THEN NULL \
                 ELSE substr({t}, {s}) END",
                s = start + 1
            ),
        }))
    }

    /// `iif(criterion, true-result [, otherwise-result])`, evaluated against
    /// the single input item: an empty or false criterion picks the
    /// otherwise-result, or the empty collection.
    fn iif_fn(&self, coll: &str, args: &[ExpressionNode]) -> Result<String, Error> {
        let (Some(criterion), Some(then)) = (args.first(), args.get(1)) else {
            return Err(Error::InvalidPath(
                "iif() requires a criterion and a true-result".into(),
            ));
        };
        let item = self.single(coll);
        let otherwise = match args.get(2) {
            Some(otherwise) => self.coll(otherwise, &item)?,
            None => self.dialect.empty_array().to_string(),
        };
        Ok(format!(
            "(CASE WHEN {} THEN {} ELSE {otherwise} END)",
            self.bool(criterion, &item)?,
            self.coll(then, &item)?,
        ))
    }

    /// `select(projection)`: the projection of every item, flattened in order.
    fn select_fn(&self, coll: &str, args: &[ExpressionNode]) -> Result<String, Error> {
        let projection = args
            .first()
            .ok_or_else(|| Error::InvalidPath("select() requires a projection".into()))?;
        let n = self.fresh();
        let item = format!("_sl{n}.value");
        let projected = self.coll(projection, &item)?;
        let items = self.dialect.elements_ord_table(coll, &format!("_sl{n}"));
        let parts = self
            .dialect
            .elements_ord_table(&projected, &format!("_sp{n}"));
        Ok(format!(
            "(SELECT {} FROM {items} CROSS JOIN LATERAL {parts})",
            self.dialect
                .agg_ordered(&format!("_sp{n}.value"), &format!("_sl{n}.ord, _sp{n}.ord")),
        ))
    }

    /// `all(criteria)`: true when the criteria is true for every item, so
    /// true for an empty input (FHIRPath §1.5.1.3).
    fn all_fn(&self, coll: &str, cond: &ExpressionNode) -> Result<String, Error> {
        let n = self.fresh();
        let item = format!("_al{n}._it");
        let pred = self.bool(cond, &item)?;
        let src = self.dialect.elements_table(coll, &format!("_al{n}"), "_it");
        Ok(self
            .dialect
            .build_array1(&self.dialect.to_json_scalar(&format!(
                "NOT EXISTS (SELECT 1 FROM {src} WHERE ({pred}) IS NOT TRUE)"
            ))))
    }

    /// The items whose 1-based position satisfies `keep`, in order.
    fn ordinal_slice(&self, coll: &str, keep: &str) -> String {
        let n = self.fresh();
        let src = self.dialect.elements_ord_table(coll, &format!("_os{n}"));
        format!(
            "(SELECT {} FROM {src} WHERE {keep})",
            self.dialect.agg_ordered("value", "ord")
        )
    }

    /// `distinct()`: each value once, at its first position.
    fn distinct_fn(&self, coll: &str) -> String {
        let n = self.fresh();
        let src = self.dialect.elements_ord_table(coll, &format!("_ds{n}"));
        format!(
            "(SELECT {} FROM (SELECT value, min(ord) AS first FROM {src} GROUP BY value) AS _dd{n})",
            self.dialect.agg_ordered("value", "first")
        )
    }

    /// The string literal argument `index` of `name`.
    fn string_arg(
        &self,
        name: &str,
        args: &[ExpressionNode],
        index: usize,
    ) -> Result<String, Error> {
        match args.get(index) {
            Some(arg @ ExpressionNode::Literal(_)) => self.string_text(Some(arg)),
            Some(_) => Err(Error::InvalidPath(format!(
                "{name}() with a computed argument is evaluated in memory"
            ))),
            None => Err(Error::InvalidPath(format!("{name}() requires an argument"))),
        }
    }

    /// The integer literal argument of `name`.
    fn int_arg(&self, name: &str, args: &[ExpressionNode]) -> Result<i64, Error> {
        args.first()
            .ok_or_else(|| Error::InvalidPath(format!("{name}() requires an argument")))
            .and_then(|arg| self.int_literal(arg))
    }

    /// `object.where(cond)` — keep the items for which `cond` is true.
    fn where_fn(&self, coll: &str, cond: &ExpressionNode) -> Result<String, Error> {
        let n = self.fresh();
        let item = format!("_w{n}._it");
        let pred = self.bool(cond, &item)?;
        let src = self.dialect.elements_table(coll, &format!("_w{n}"), "_it");
        Ok(format!(
            "(SELECT {} FROM {src} WHERE {pred})",
            self.dialect.agg(&format!("_w{n}._it")),
        ))
    }

    fn join_fn(&self, coll: &str, args: &[ExpressionNode]) -> Result<String, Error> {
        let sep = match args.first() {
            Some(a) => self.string_text(Some(a))?,
            None => String::new(),
        };
        let n = self.fresh();
        let src = self.dialect.elements_table(coll, &format!("_jn{n}"), "_e");
        let joined = self
            .dialect
            .build_array1(&self.dialect.to_json_scalar(&format!(
                "string_agg({}, {})",
                self.dialect.scalar_text("_e"),
                sql_string(&sep)
            )));
        // join() over an empty collection yields the empty collection (null),
        // not an empty string. (FHIR/sql-on-fhir.js fn_join)
        Ok(format!(
            "(SELECT CASE WHEN count(*) = 0 THEN {empty} ELSE {joined} END FROM {src})",
            empty = self.dialect.empty_array(),
        ))
    }

    fn extension_fn(&self, coll: &str, url: &str) -> Result<String, Error> {
        let nav_ext = self.nav(coll, "extension");
        let n = self.fresh();
        let url = sql_string(url);
        let src = self
            .dialect
            .elements_table(&nav_ext, &format!("_x{n}"), "_e");
        Ok(format!(
            "(SELECT {agg} FROM {src} WHERE _x{n}._e ->> 'url' = {url})",
            agg = self.dialect.agg(&format!("_x{n}._e")),
        ))
    }

    fn reference_key(
        &self,
        coll: &str,
        type_arg: Option<&ExpressionNode>,
    ) -> Result<String, Error> {
        let src = self.dialect.elements_table(coll, "_refs", "_input");
        let rows = self.reference_rows(&format!("(SELECT _refs._input FROM {src})"), type_arg)?;
        Ok(format!(
            "(SELECT {} FROM ({rows}) _keys)",
            self.dialect.agg("_keys.value")
        ))
    }

    fn reference_rows(
        &self,
        source: &str,
        type_arg: Option<&ExpressionNode>,
    ) -> Result<String, Error> {
        let n = self.fresh();
        let refexpr = format!("(_r{n}._e ->> 'reference')");
        let is_frag = format!("{refexpr} LIKE '#%'");
        // Match the in-memory key space. Never turn an external URL or
        // an empty fragment into a local key.
        let relative = format!("ltrim({refexpr}, '/')");
        let key = format!(
            "CASE WHEN {is_frag} THEN substring({refexpr} from 2) WHEN {refexpr} NOT LIKE 'urn:%' AND {refexpr} NOT LIKE '%://%' THEN split_part({relative}, '/', 2) END"
        );
        let guard = match type_arg {
            Some(t) => {
                let ty = sql_string(&self.type_name(t)?);
                // A contained resource's type is its declared `resourceType`,
                // falling back to the Reference.type element; a normal
                // reference's type is its leading path segment.
                let contained_src = self.dialect.elements_table(
                    &format!(
                        "coalesce({root} -> 'contained', {empty})",
                        root = self.root,
                        empty = self.dialect.empty_array()
                    ),
                    "_ct",
                    "_ce",
                );
                let contained_ty = format!(
                    "(SELECT _ct._ce ->> 'resourceType' \
                     FROM {contained_src} \
                     WHERE _ct._ce ->> 'id' = substring({refexpr} from 2) LIMIT 1)"
                );
                format!(
                    " AND (CASE WHEN {is_frag} \
                       THEN coalesce({contained_ty}, _r{n}._e ->> 'type') = {ty} \
                       ELSE split_part({relative}, '/', 1) = {ty} END)"
                )
            }
            None => String::new(),
        };
        let valid = self.dialect.is_string(&format!("_r{n}._e -> 'reference'"));
        let barrier = if self.dialect == Dialect::Postgres {
            " OFFSET 0"
        } else {
            ""
        };
        Ok(format!(
            "SELECT {} AS value FROM (SELECT {key} AS id FROM {source} AS _r{n}(_e) WHERE {valid}{guard}{barrier}) _key{n} WHERE _key{n}.id <> ''",
            self.dialect.to_json_scalar(&format!("_key{n}.id"))
        ))
    }

    fn resource_key(&self, coll: &str) -> Result<String, Error> {
        let n = self.fresh();
        let src = self.dialect.elements_table(coll, &format!("_k{n}"), "_e");
        Ok(format!(
            "(SELECT {agg} FROM {src})",
            agg = self.dialect.agg(&format!("_k{n}._e -> 'id'")),
        ))
    }

    /// FHIR precision boundary. Numbers use the decimal half-ulp boundary;
    /// date/dateTime/time strings are widened to their precision-filled bounds
    /// (`lowBoundary` to the earliest instant, `highBoundary` to the latest).
    fn boundary(&self, coll: &str, low: bool, hint: BoundaryType) -> String {
        let sign = if low { "-" } else { "+" };
        let n = self.fresh();
        let e = format!("_b{n}._e");
        let t = self.dialect.scalar_text(&e);
        let num = self.dialect.num_cast();
        let numeric = format!(
            "(({t})::{num} {sign} (0.5 / power(10, coalesce(length(nullif(split_part({t}, '.', 2), '')), 0))::{num}))"
        );
        let d = self.dialect;
        let string_bound = match hint {
            BoundaryType::Date => date_bound(d, &t, low),
            BoundaryType::DateTime => datetime_bound(d, &t, low),
            BoundaryType::Time => time_bound(d, &t, low),
            BoundaryType::Unknown => format!(
                "CASE WHEN position(':' in {t}) > 0 THEN {} ELSE {} END",
                time_bound(d, &t, low),
                date_bound(d, &t, low)
            ),
        };
        let src = self.dialect.elements_table(coll, &format!("_b{n}"), "_e");
        format!(
            "(SELECT {agg} FROM {src})",
            agg = self.dialect.agg(&format!(
                "CASE WHEN {is_num} THEN {num_j} WHEN {is_str} THEN {str_j} ELSE {e} END",
                is_num = self.dialect.is_number(&e),
                num_j = self.dialect.to_json_scalar(&numeric),
                is_str = self.dialect.is_string(&e),
                str_j = self.dialect.to_json_scalar(&string_bound),
            )),
        )
    }

    /// `object.ofType(T)` — FHIR choice elements are stored as `<base><Type>`.
    fn of_type(
        &self,
        object: &ExpressionNode,
        type_arg: Option<&ExpressionNode>,
        ctx: &str,
    ) -> Result<String, Error> {
        let arg = type_arg
            .ok_or_else(|| Error::InvalidPath("ofType() requires a type argument".into()))?;
        let tname = capitalize_first(&self.type_name(arg)?);
        match object {
            ExpressionNode::PropertyAccess(p) => {
                let base = self.coll(&p.object, ctx)?;
                Ok(self.nav(&base, &format!("{}{}", p.property, tname)))
            }
            ExpressionNode::Identifier(idn) if idn.name != self.resource_type => Ok(self.nav(
                &self.dialect.build_array1(ctx),
                &format!("{}{}", idn.name, tname),
            )),
            ExpressionNode::Parenthesized(e) => self.of_type(e, type_arg, ctx),
            _ => self.coll(object, ctx),
        }
    }

    // --- Boolean lowering for `where` filters and comparisons. ---

    pub(super) fn bool(&self, node: &ExpressionNode, item: &str) -> Result<String, Error> {
        match node {
            ExpressionNode::Parenthesized(e) => self.bool(e, item),
            ExpressionNode::MethodCall(m)
                if self.dialect == Dialect::Postgres
                    && m.method == "exists"
                    && m.arguments.is_empty()
                    && let ExpressionNode::Identifier(field) = &*m.object
                    && field.name != self.resource_type =>
            {
                let key = sql_string(&field.name);
                // The presence predicate can use jsonb_ops GIN. Recheck
                // empty arrays and explicit nulls, which also have the key.
                Ok(format!(
                    "({item} IS NOT NULL AND {item} ? {key} AND COALESCE(({item} -> {key}) NOT IN ('null'::jsonb, '[]'::jsonb), false))"
                ))
            }
            ExpressionNode::MethodCall(m)
                if matches!(m.method.as_str(), "exists" | "empty")
                    && let Some(value) =
                        self.pg_measure(&m.object, &m.method, &m.arguments, item)? =>
            {
                Ok(value)
            }
            ExpressionNode::UnaryOperation(u) if matches!(u.operator, UnaryOperator::Not) => {
                Ok(format!("(NOT {})", self.bool(&u.operand, item)?))
            }
            ExpressionNode::BinaryOperation(b) => self.bool_binop(b, item),
            ExpressionNode::Literal(l) => match &l.value {
                LiteralValue::Boolean(v) => Ok(v.to_string()),
                _ => self.scalar_bool(node, item),
            },
            _ => self.scalar_bool(node, item),
        }
    }

    /// Extract the singleton of `node` as text and cast to a SQL boolean.
    fn scalar_bool(&self, node: &ExpressionNode, item: &str) -> Result<String, Error> {
        Ok(format!(
            "{}::{}",
            self.dialect.scalar_text(&self.scalar_jsonb(node, item)?),
            self.dialect.bool_cast()
        ))
    }

    fn bool_binop(
        &self,
        b: &octofhir_fhirpath::ast::BinaryOperationNode,
        item: &str,
    ) -> Result<String, Error> {
        use BinaryOperator::*;
        let logical = |op: &str, l: &str, r: &str| format!("({l} {op} {r})");
        match b.operator {
            And => Ok(logical(
                "AND",
                &self.bool(&b.left, item)?,
                &self.bool(&b.right, item)?,
            )),
            Or => Ok(logical(
                "OR",
                &self.bool(&b.left, item)?,
                &self.bool(&b.right, item)?,
            )),
            Xor => Ok(logical(
                "<>",
                &self.bool(&b.left, item)?,
                &self.bool(&b.right, item)?,
            )),
            Implies => Ok(format!(
                "((NOT {}) OR {})",
                self.bool(&b.left, item)?,
                self.bool(&b.right, item)?
            )),
            Equal => Ok(format!(
                "({} = {})",
                self.scalar_jsonb(&b.left, item)?,
                self.scalar_jsonb(&b.right, item)?
            )),
            NotEqual => Ok(format!(
                "({} <> {})",
                self.scalar_jsonb(&b.left, item)?,
                self.scalar_jsonb(&b.right, item)?
            )),
            Equivalent => self.equivalent(b, item),
            NotEquivalent => Ok(format!("(NOT {})", self.equivalent(b, item)?)),
            LessThan => self.cmp("<", b, item),
            LessThanOrEqual => self.cmp("<=", b, item),
            GreaterThan => self.cmp(">", b, item),
            GreaterThanOrEqual => self.cmp(">=", b, item),
            other => Err(Error::InvalidPath(format!(
                "unsupported boolean operator {other:?}"
            ))),
        }
    }

    /// `~` (FHIRPath §1.6.1.2): never empty; `{} ~ {}` is true and a value
    /// is not equivalent to the empty collection. Strings are equivalent
    /// ignoring case and treating every Unicode White_Space character as a
    /// space, without collapsing runs or trimming (§1.6.1.2.3).
    fn equivalent(
        &self,
        b: &octofhir_fhirpath::ast::BinaryOperationNode,
        item: &str,
    ) -> Result<String, Error> {
        let l = self.scalar_jsonb(&b.left, item)?;
        let r = self.scalar_jsonb(&b.right, item)?;
        let whitespace = sql_string(&format!("[{WHITE_SPACE}]"));
        let fold = |j: &str| {
            format!(
                "lower(regexp_replace({}, {whitespace}, ' ', 'g'))",
                self.dialect.scalar_text(j)
            )
        };
        Ok(format!(
            "(CASE WHEN {ls} AND {rs} THEN {lf} = {rf} ELSE ({l} IS NOT DISTINCT FROM {r}) END)",
            ls = self.dialect.is_string(&l),
            rs = self.dialect.is_string(&r),
            lf = fold(&l),
            rf = fold(&r),
        ))
    }

    fn cmp(
        &self,
        op: &str,
        b: &octofhir_fhirpath::ast::BinaryOperationNode,
        item: &str,
    ) -> Result<String, Error> {
        Ok(format!(
            "({} {op} {})",
            self.scalar_jsonb(&b.left, item)?,
            self.scalar_jsonb(&b.right, item)?
        ))
    }

    /// A single JSONB value (the FHIRPath singleton) for use in comparisons.
    fn scalar_jsonb(&self, node: &ExpressionNode, item: &str) -> Result<String, Error> {
        if let ExpressionNode::Literal(l) = node {
            return self.literal_jsonb(&l.value);
        }
        if let ExpressionNode::Identifier(field) = node
            && field.name != self.resource_type
            && self.dialect == Dialect::Postgres
        {
            if item == self.root && self.scalar_fields.contains(&field.name) {
                return Ok(format!("({item} -> {})", sql_string(&field.name)));
            }
            if let Some(value) = self.dialect.scalar_property(item, &field.name) {
                return Ok(value);
            }
        }
        let coll = self.coll(node, item)?;
        let n = self.fresh();
        let src = self.dialect.elements_table(&coll, &format!("_sq{n}"), "_s");
        Ok(format!("(SELECT _s FROM {src})"))
    }

    /// A JSONB value for a binary/unary expression used as a column value.
    fn value_jsonb(&self, node: &ExpressionNode, item: &str) -> Result<String, Error> {
        match node {
            ExpressionNode::BinaryOperation(b) => {
                use BinaryOperator::*;
                let num = self.dialect.num_cast();
                let lnum = |g: &Self| -> Result<String, Error> {
                    Ok(format!(
                        "{}::{num}",
                        g.dialect.scalar_text(&g.scalar_jsonb(&b.left, item)?)
                    ))
                };
                let rnum = |g: &Self| -> Result<String, Error> {
                    Ok(format!(
                        "{}::{num}",
                        g.dialect.scalar_text(&g.scalar_jsonb(&b.right, item)?)
                    ))
                };
                let arith = |g: &Self, op: &str| -> Result<String, Error> {
                    Ok(g.dialect
                        .to_json_scalar(&format!("{} {op} {}", lnum(g)?, rnum(g)?)))
                };
                match b.operator {
                    Add => arith(self, "+"),
                    Subtract => arith(self, "-"),
                    Multiply => arith(self, "*"),
                    Divide => arith(self, "/"),
                    Modulo => arith(self, "%"),
                    IntegerDivide => Ok(self.dialect.to_json_scalar(&format!(
                        "trunc({} / {})",
                        lnum(self)?,
                        rnum(self)?
                    ))),
                    Concatenate => Ok(self.dialect.to_json_scalar(&format!(
                        "{} || {}",
                        self.dialect.scalar_text(&self.scalar_jsonb(&b.left, item)?),
                        self.dialect
                            .scalar_text(&self.scalar_jsonb(&b.right, item)?)
                    ))),
                    _ => Ok(self.dialect.to_json_scalar(&self.bool(node, item)?)),
                }
            }
            ExpressionNode::UnaryOperation(u) => match u.operator {
                UnaryOperator::Not => Ok(self.dialect.to_json_scalar(&self.bool(node, item)?)),
                UnaryOperator::Negate => Ok(self.dialect.to_json_scalar(&format!(
                    "- {}::{}",
                    self.dialect
                        .scalar_text(&self.scalar_jsonb(&u.operand, item)?),
                    self.dialect.num_cast()
                ))),
                UnaryOperator::Positive => Ok(self.dialect.to_json_scalar(&format!(
                    "{}::{}",
                    self.dialect
                        .scalar_text(&self.scalar_jsonb(&u.operand, item)?),
                    self.dialect.num_cast()
                ))),
            },
            _ => Ok(self.dialect.to_json_scalar(&self.bool(node, item)?)),
        }
    }

    fn literal_jsonb(&self, v: &LiteralValue) -> Result<String, Error> {
        let txt = self.dialect.text_cast();
        let num = self.dialect.num_cast();
        let int = self.dialect.int_cast();
        let j = |x: &str| self.dialect.to_json_scalar(x);
        Ok(match v {
            LiteralValue::String(s) => j(&format!("{}::{txt}", sql_string(s))),
            LiteralValue::Integer(i) | LiteralValue::Long(i) => j(&format!("{i}::{int}")),
            LiteralValue::Decimal(d) => j(&format!("{d}::{num}")),
            LiteralValue::Boolean(b) => j(&b.to_string()),
            LiteralValue::Date(_) | LiteralValue::DateTime(_) | LiteralValue::Time(_) => {
                let s = v.to_string();
                let s = s.trim_start_matches('@');
                j(&format!("{}::{txt}", sql_string(s)))
            }
            LiteralValue::Quantity { value, .. } => j(&format!("{value}::{num}")),
        })
    }

    fn int_literal(&self, node: &ExpressionNode) -> Result<i64, Error> {
        match node {
            ExpressionNode::Literal(l) => match &l.value {
                LiteralValue::Integer(i) | LiteralValue::Long(i) => Ok(*i),
                other => Err(Error::InvalidPath(format!(
                    "expected integer index, got {other}"
                ))),
            },
            ExpressionNode::Parenthesized(e) => self.int_literal(e),
            other => Err(Error::InvalidPath(format!(
                "index must be an integer literal, got {}",
                other.node_type()
            ))),
        }
    }

    fn type_name(&self, node: &ExpressionNode) -> Result<String, Error> {
        match node {
            ExpressionNode::Identifier(n) => Ok(n.name.clone()),
            ExpressionNode::TypeInfo(t) => Ok(t.name.clone()),
            other => Err(Error::InvalidPath(format!(
                "expected a type name, got {}",
                other.node_type()
            ))),
        }
    }

    fn string_text(&self, node: Option<&ExpressionNode>) -> Result<String, Error> {
        match node {
            Some(ExpressionNode::Literal(l)) => match &l.value {
                LiteralValue::String(s) => Ok(s.clone()),
                other => Ok(other.to_string()),
            },
            Some(other) => Err(Error::InvalidPath(format!(
                "expected a string literal, got {}",
                other.node_type()
            ))),
            None => Ok(String::new()),
        }
    }

    /// Replace `%name` constant references with their FHIRPath literal text.
    /// Errors on a reference to an undefined constant.
    pub(super) fn substitute(&self, path: &str) -> Result<String, Error> {
        substitute_constants(path, &self.constants)
    }
}

/// `text` as an SQL string literal. Text that comes from a view (literals,
/// separators, URLs, type names) reaches generated SQL only through this:
/// standard SQL quoting, a quote doubled, which PostgreSQL (with the default
/// `standard_conforming_strings`) and DuckDB both read literally.
fn sql_string(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The Unicode White_Space characters (PropList.txt), which string
/// equivalence treats as one another. Listed rather than `\s`, which
/// PostgreSQL and DuckDB define differently.
const WHITE_SPACE: &str = "\u{9}\u{a}\u{b}\u{c}\u{d}\u{20}\u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}";
