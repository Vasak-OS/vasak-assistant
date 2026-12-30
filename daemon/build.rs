//! Embebe el seed del corpus de ayuda en el binario del demonio.
//!
//! Lee los `*.md` de `help-seed/` (el extracto how-to que produce
//! `generar-corpus-ayuda`, versionado en el repo) y genera un `SEED_FILES` con el
//! contenido de cada uno por `include_str!`. Así la habilidad `help` queda
//! **disponible out-of-the-box**, sin depender de que el paquete instale un corpus
//! en `/usr/share/vasak-assistant/help` (que de todos modos, cuando exista, tiene
//! prioridad sobre el seed). No se recorre el home: sólo esta carpeta del repo.
//!
//! Es un extracto acotado (sólo `docs/user`), no todo el sitio: pesa unas decenas de
//! KiB en el binario.

use std::path::Path;

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let seed_dir = Path::new(&manifest).join("help-seed");
    println!("cargo:rerun-if-changed={}", seed_dir.display());

    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&seed_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md") {
                files.push(path);
            }
        }
    }
    // Orden determinístico: el índice no debe depender del orden del filesystem.
    files.sort();

    let mut code = String::from("pub static SEED_FILES: &[(&str, &str)] = &[\n");
    for path in &files {
        println!("cargo:rerun-if-changed={}", path.display());
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("nombre de archivo del seed");
        let full = path.to_str().expect("ruta del seed en UTF-8");
        // `{:?}` escapa el literal de cadena de Rust de forma segura.
        code.push_str(&format!("    ({name:?}, include_str!({full:?})),\n"));
    }
    code.push_str("];\n");

    let out = Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("help_seed_generated.rs");
    std::fs::write(&out, code).expect("escribir el seed generado");
}
