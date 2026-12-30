//! Read a projected schematic JSON file and inspect canonical connectivity.
use std::{env, error::Error, fs};
use tokito_schematic::{
    core::ConnectivitySnapshot,
    models::{core_from_v2, CompatibilitySeverity, SchematicDocument},
};

fn main() -> Result<(), Box<dyn Error>> {
    let path = env::args_os()
        .nth(1)
        .ok_or("expected a schematic JSON path")?;
    let source: SchematicDocument = serde_json::from_slice(&fs::read(path)?)?;
    let imported = core_from_v2(&source)?;
    for diagnostic in &imported.diagnostics {
        eprintln!("{diagnostic:?}");
        if diagnostic.severity == CompatibilitySeverity::Error {
            return Err("document conversion failed".into());
        }
    }
    let snapshot = ConnectivitySnapshot::build(&imported.document);
    println!(
        "Sheets {} · Nets {} · Mapped pins {}",
        imported.document.sheets.len(),
        snapshot.nets.len(),
        snapshot.pin_nets.len()
    );
    for diagnostic in &snapshot.diagnostics {
        eprintln!("{diagnostic:?}");
    }
    if !snapshot.diagnostics.is_empty() {
        return Err("connectivity needs review".into());
    }
    Ok(())
}
