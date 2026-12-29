//! Compile one ViewDefinition and write one JSON array per output row.
use std::io::{self, BufRead, Write};

use octofhir_sof::{CompiledView, ViewDefinition};
use serde_json::Value;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("usage: stream_view VIEW.json < resources.ndjson")?;
    let view = ViewDefinition::parse(&std::fs::read_to_string(path)?)?;
    let compiled = CompiledView::compile(&view).await?;
    let mut out = io::BufWriter::new(io::stdout().lock());

    for (index, line) in io::stdin().lock().lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resource: Value =
            serde_json::from_str(&line).map_err(|e| format!("input line {}: {e}", index + 1))?;
        let rows = compiled
            .execute_resource(&resource)
            .await
            .map_err(|e| format!("input line {}: {e}", index + 1))?;
        for row in rows {
            serde_json::to_writer(&mut out, &row)?;
            writeln!(out)?;
        }
    }
    out.flush()?;
    Ok(())
}
