//! Measure generation separately from JSON parsing. Input is a JSON
//! object mapping case names to ViewDefinition objects. No SQL is executed.
//! Run with cargo run --release -p octofhir-sof --example profile_views -- views.json
use octofhir_sof::{Dialect, SqlGenerator, ViewDefinition};
use serde_json::{Value, json};
use std::{collections::BTreeMap, error::Error, hint::black_box, time::Instant};

fn sample<T>(iterations: usize, mut f: impl FnMut() -> T) -> Value {
    for _ in 0..10 {
        black_box(f());
    }
    let mut ns = Vec::with_capacity(21);
    for _ in 0..21 {
        let start = Instant::now();
        for _ in 0..iterations {
            black_box(f());
        }
        ns.push(start.elapsed().as_nanos() / iterations as u128);
    }
    ns.sort_unstable();
    json!({"median_ns":ns[10],"p95_batch_ns":ns[19]})
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("expected path to JSON object of named views")?;
    let iterations = args
        .next()
        .map(|s| s.parse::<std::num::NonZeroUsize>())
        .transpose()?
        .map_or(100, |n| n.get());
    let cases: BTreeMap<String, Value> = serde_json::from_slice(&std::fs::read(path)?)?;
    let mut results = BTreeMap::new();
    for (id, raw) in cases {
        let input = serde_json::to_string(&raw)?;
        let view = match ViewDefinition::parse(&input) {
            Ok(view) => view,
            Err(e) => {
                results.insert(id, json!({"parse_error":e.to_string()}));
                continue;
            }
        };
        let mut result = json!({"resource":view.resource,"parse":sample(iterations,||ViewDefinition::parse(black_box(&input)))});
        for (name, dialect) in [("postgres", Dialect::Postgres), ("duckdb", Dialect::DuckDb)] {
            let generator = SqlGenerator::new().with_dialect(dialect);
            result[name] = match generator.generate(&view) {
                Ok(g) => json!({"columns":g.columns.len(),"bytes":g.sql.len(),"sql":g.sql,
                    "generate":sample(iterations,||generator.generate(black_box(&view)))}),
                Err(e) => json!({"error":e.to_string()}),
            };
        }
        results.insert(id, result);
    }
    println!("{}", serde_json::to_string_pretty(&results)?);
    Ok(())
}
