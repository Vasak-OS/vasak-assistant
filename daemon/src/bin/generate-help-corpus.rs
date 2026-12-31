//! Generador del corpus de ayuda de Lince.
//!
//! Extrae la documentación de «cómo hacer las cosas» del sitio de VasakOS
//! (`website/content/docs`, en español e inglés) y la escribe al formato que lee la
//! habilidad `help` (ver `daemon/src/skills/help.rs`): un `*.md` por página, con un
//! front matter `title:` / `source:` donde `source` es la **URL pública** de la
//! página (la cita que Lince le muestra a la persona).
//!
//! Es una herramienta de **build/empaquetado**, no se ejecuta en caliente: produce
//! un extracto ACOTADO (sólo las secciones how-to, no todo el sitio). El demonio
//! trae embebido un seed de este mismo extracto (ver `build.rs`), y el paquete puede
//! instalar un corpus más completo en `/usr/share/vasak-assistant/help` corriendo
//! esta herramienta en build (paso de empaquetado de devops).
//!
//! Uso:
//!
//! ```text
//! generate-help-corpus --website <ruta/al/checkout/website> --out <carpeta> \
//!     [--section docs/user --section docs/devs]
//! ```
//!
//! Sin `--section`, toma `docs/user` y `docs/devs`. El mapeo de URL sigue la config
//! de Hugo del sitio: el español en la raíz y el inglés bajo `/en/`
//! (`defaultContentLanguageInSubdir: false`), con `baseURL`
//! `https://os.vasak.net.ar/`. Se saltean los borradores (`draft: true`), que Hugo
//! no publica y cuya cita daría 404.
//!
//! Límites conocidos (a propósito, para el conjunto de documentación actual): la URL
//! se deriva de la ruta del archivo, así que **no** se respetan los `slug:`/`url:` del
//! front matter; los shortcodes de Hugo y los enlaces relativos del cuerpo pasan tal
//! cual (el modelo igual recibe el texto); y la carpeta de salida no se limpia antes
//! de escribir (el paso de empaquetado parte de una carpeta limpia).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// La base pública del sitio (de la config de Hugo, `baseURL`). Termina en `/`.
const BASE_URL: &str = "https://os.vasak.net.ar/";

/// Las secciones how-to por omisión, relativas a `website/content`.
const DEFAULT_SECTIONS: &[&str] = &["docs/user", "docs/devs"];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match Args::parse(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("error: {message}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match run(&parsed) {
        Ok(summary) => {
            println!(
                "corpus de ayuda generado: {} documentos, {} KiB en {}",
                summary.files,
                summary.bytes / 1024,
                parsed.out.display()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "uso: generate-help-corpus --website <ruta> --out <carpeta> \
                     [--section docs/user]...";

/// Los argumentos de la línea de comandos ya validados.
struct Args {
    website: PathBuf,
    out: PathBuf,
    sections: Vec<String>,
}

impl Args {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut website = None;
        let mut out = None;
        let mut sections = Vec::new();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--website" => {
                    website = Some(PathBuf::from(
                        it.next().ok_or("falta el valor de --website")?,
                    ))
                }
                "--out" => out = Some(PathBuf::from(it.next().ok_or("falta el valor de --out")?)),
                "--section" => {
                    sections.push(it.next().ok_or("falta el valor de --section")?.clone())
                }
                other => return Err(format!("argumento desconocido «{other}»")),
            }
        }
        let website = website.ok_or("falta --website")?;
        let out = out.ok_or("falta --out")?;
        if sections.is_empty() {
            sections = DEFAULT_SECTIONS.iter().map(|s| (*s).to_owned()).collect();
        }
        Ok(Self {
            website,
            out,
            sections,
        })
    }
}

/// El resumen de una corrida: cuántos documentos y cuántos bytes se escribieron.
struct Summary {
    files: usize,
    bytes: usize,
}

/// Genera el corpus: recorre cada sección bajo `website/content`, convierte cada
/// página how-to y la escribe en `out`.
fn run(args: &Args) -> std::io::Result<Summary> {
    let content = args.website.join("content");
    if !content.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "no se encontró «content» en el sitio ({}): ¿es el checkout del repo website?",
                args.website.display()
            ),
        ));
    }
    std::fs::create_dir_all(&args.out)?;
    let mut files = 0;
    let mut bytes = 0;
    // Nombres de salida ya escritos: dos páginas de rutas distintas pueden aplanar al
    // mismo nombre (`a/b.md` y `a-b.md`); se avisa y se saltea la segunda en vez de
    // pisarla en silencio.
    let mut written: HashSet<String> = HashSet::new();
    for section in &args.sections {
        let dir = content.join(section);
        if !dir.is_dir() {
            eprintln!("aviso: la sección «{section}» no existe en el sitio; se saltea");
            continue;
        }
        let mut pages = Vec::new();
        collect_pages(&dir, &mut pages)?;
        pages.sort();
        for page in pages {
            let rel = page.strip_prefix(&content).unwrap_or(&page);
            let raw = std::fs::read_to_string(&page)?;
            let Some(doc) = convert_page(rel, &raw) else {
                continue;
            };
            let name = out_name(rel);
            if !written.insert(name.clone()) {
                eprintln!(
                    "aviso: «{}» choca con un documento ya escrito ({name}); se saltea",
                    rel.display()
                );
                continue;
            }
            let out_path = args.out.join(&name);
            std::fs::write(&out_path, &doc.text)?;
            files += 1;
            bytes += doc.text.len();
        }
    }
    Ok(Summary { files, bytes })
}

/// Junta las páginas (`*.md`) de una sección, salteando los índices (`_index*`),
/// que son portada de sección y no una guía.
fn collect_pages(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_pages(&path, out)?;
        } else if is_markdown_page(&path) {
            out.push(path);
        }
    }
    Ok(())
}

/// Si la ruta es una página Markdown que vale como guía: termina en `.md` y no es un
/// `_index` (portada de sección).
fn is_markdown_page(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".md") && !name.starts_with("_index")
}

/// Un documento del corpus ya armado.
struct CorpusDoc {
    text: String,
}

/// Convierte una página del sitio (ruta relativa a `content`, texto crudo) en un
/// documento del corpus. Devuelve `None` si la página no tiene cuerpo con texto.
fn convert_page(content_rel: &Path, raw: &str) -> Option<CorpusDoc> {
    let (front, body) = split_front_matter(raw);
    // Hugo no publica los borradores: su URL daría 404, así que no se citan.
    if front_value(front, "draft").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return None;
    }
    let title = front_value(front, "title");
    let description = front_value(front, "description");
    let (_, url) = page_url(content_rel);
    let title = title
        .filter(|t| !t.is_empty())
        .or_else(|| first_heading(body))
        .unwrap_or_else(|| slug_of(content_rel));
    // El cuerpo del corpus: la descripción (buen resumen para la búsqueda) y después
    // el texto de la página.
    let body = body.trim();
    if body.is_empty() && description.is_none() {
        return None;
    }
    let mut content = String::new();
    if let Some(description) = &description {
        if !description.is_empty() {
            content.push_str(description);
            content.push_str("\n\n");
        }
    }
    content.push_str(body);
    let text = format!(
        "---\ntitle: {title}\nsource: {url}\n---\n\n{}\n",
        content.trim()
    );
    Some(CorpusDoc { text })
}

/// Separa el front matter YAML de Hugo (`---` … `---` al inicio) del cuerpo. Sin
/// front matter, el front es vacío y el cuerpo es todo el texto.
fn split_front_matter(raw: &str) -> (&str, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return ("", trimmed);
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\n', '\r']) == "---" {
            return (&rest[..offset], &rest[offset + line.len()..]);
        }
        offset += line.len();
    }
    ("", trimmed)
}

/// El valor de una clave del front matter YAML, sin comillas. Sólo soporta valores
/// de una línea (`title`, `description`), que es lo que traen las páginas de la doc.
fn front_value(front: &str, key: &str) -> Option<String> {
    front.lines().find_map(|line| {
        let value = line.strip_prefix(key)?.strip_prefix(':')?.trim();
        // Un valor vacío o un escalar de bloque YAML (`>`, `|`, con sus modificadores)
        // no es un valor de una sola línea: se ignora para caer a la reserva, en vez
        // de meter el indicador como si fuera el texto.
        if value.is_empty() || matches!(value, ">" | "|" | ">-" | "|-" | ">+" | "|+") {
            return None;
        }
        Some(unquote(value))
    })
}

/// Saca las comillas (dobles o simples) que envuelven un valor del front matter.
fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'"' || bytes[0] == b'\'')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        return value[1..value.len() - 1].to_owned();
    }
    value.to_owned()
}

/// El primer encabezado Markdown (`# …`) del cuerpo, si hay.
fn first_heading(body: &str) -> Option<String> {
    body.lines().find_map(|line| {
        line.strip_prefix('#')
            .map(|h| h.trim_start_matches('#').trim().to_owned())
            .filter(|h| !h.is_empty())
    })
}

/// El idioma (`es`/`en`) y la URL pública de una página, de su ruta relativa a
/// `content`. El español va a la raíz y el inglés bajo `/en/`
/// (`defaultContentLanguageInSubdir: false`). Una página
/// `docs/user/errors.md` → `https://os.vasak.net.ar/docs/user/errors/`; su
/// `errors.en.md` → `https://os.vasak.net.ar/en/docs/user/errors/`.
fn page_url(content_rel: &Path) -> (String, String) {
    let rel = content_rel.to_string_lossy().replace('\\', "/");
    let (lang, path_no_ext) = if let Some(stem) = rel.strip_suffix(".en.md") {
        ("en".to_owned(), stem.to_owned())
    } else if let Some(stem) = rel.strip_suffix(".md") {
        ("es".to_owned(), stem.to_owned())
    } else {
        ("es".to_owned(), rel.clone())
    };
    let prefix = if lang == "en" { "en/" } else { "" };
    // Un leaf bundle (`errors/index.md`) se publica como `.../errors/`, no
    // `.../errors/index/`: se saca el `/index` final para que la cita no dé 404.
    let page_path = path_no_ext.strip_suffix("/index").unwrap_or(&path_no_ext);
    let url = format!("{BASE_URL}{prefix}{page_path}/");
    (lang, url)
}

/// El slug de una página (el nombre del archivo sin la extensión ni el sufijo de
/// idioma), para el título de reserva.
fn slug_of(content_rel: &Path) -> String {
    let name = content_rel
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.strip_suffix(".en.md")
        .or_else(|| name.strip_suffix(".md"))
        .unwrap_or(&name)
        .to_owned()
}

/// El nombre del archivo del corpus para una página: la ruta relativa con `/` → `-`
/// y el idioma como sufijo, así nunca chocan dos páginas de secciones o idiomas
/// distintos. `docs/user/errors.en.md` → `docs-user-errors.en.md`.
fn out_name(content_rel: &Path) -> String {
    let (lang, _) = page_url(content_rel);
    let rel = content_rel.to_string_lossy().replace('\\', "/");
    let path_no_ext = rel
        .strip_suffix(".en.md")
        .or_else(|| rel.strip_suffix(".md"))
        .unwrap_or(&rel);
    format!("{}.{lang}.md", path_no_ext.replace('/', "-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_url_del_espanol_va_a_la_raiz() {
        let (lang, url) = page_url(Path::new("docs/user/errors.md"));
        assert_eq!(lang, "es");
        assert_eq!(url, "https://os.vasak.net.ar/docs/user/errors/");
    }

    #[test]
    fn la_url_del_ingles_va_bajo_en() {
        let (lang, url) = page_url(Path::new("docs/user/errors.en.md"));
        assert_eq!(lang, "en");
        assert_eq!(url, "https://os.vasak.net.ar/en/docs/user/errors/");
    }

    #[test]
    fn el_nombre_de_salida_aplana_la_ruta_y_marca_el_idioma() {
        assert_eq!(
            out_name(Path::new("docs/user/errors.md")),
            "docs-user-errors.es.md"
        );
        assert_eq!(
            out_name(Path::new("docs/devs/debugging.en.md")),
            "docs-devs-debugging.en.md"
        );
    }

    #[test]
    fn los_indices_de_seccion_no_son_paginas() {
        assert!(!is_markdown_page(Path::new("docs/user/_index.md")));
        assert!(!is_markdown_page(Path::new("docs/user/_index.en.md")));
        assert!(is_markdown_page(Path::new("docs/user/errors.md")));
        assert!(!is_markdown_page(Path::new("docs/user/logo.png")));
    }

    #[test]
    fn convertir_una_pagina_arma_el_front_matter_con_titulo_y_fuente() {
        let raw = "---\ntitle: \"El escritorio no arranca\"\nweight: 41\ndescription: \"Qué hacer cuando no inicia.\"\n---\n\n## Llegar a una terminal\n\nTexto.\n";
        let doc = convert_page(Path::new("docs/user/errors.md"), raw).unwrap();
        assert!(doc
            .text
            .starts_with("---\ntitle: El escritorio no arranca\nsource: https://os.vasak.net.ar/docs/user/errors/\n---"));
        assert!(doc.text.contains("Qué hacer cuando no inicia."));
        assert!(doc.text.contains("Llegar a una terminal"));
    }

    #[test]
    fn una_pagina_sin_titulo_cae_al_primer_encabezado() {
        let raw = "---\nweight: 1\n---\n\n# Un título\n\nCuerpo.\n";
        let doc = convert_page(Path::new("docs/user/x.md"), raw).unwrap();
        assert!(doc.text.contains("title: Un título"));
    }

    #[test]
    fn una_pagina_vacia_no_genera_documento() {
        let raw = "---\ntitle: \"Vacía\"\n---\n\n   \n";
        assert!(convert_page(Path::new("docs/user/x.md"), raw).is_none());
    }

    #[test]
    fn se_sacan_las_comillas_del_front_matter() {
        assert_eq!(unquote("\"hola\""), "hola");
        assert_eq!(unquote("'hola'"), "hola");
        assert_eq!(unquote("hola"), "hola");
    }

    // ── Extremo a extremo: `run` sobre una carpeta de sitio real ──

    /// Un directorio temporal único que se borra al soltarlo.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "vasak-gen-ayuda-{}-{}",
                std::process::id(),
                N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn run_genera_el_corpus_con_la_cita_exacta_y_saltea_indices_y_paginas_vacias() {
        let site = Tmp::new();
        site.write(
            "content/docs/user/foo.md",
            "---\ntitle: \"Cómo hacer foo\"\ndescription: Resumen de foo.\n---\n\nPasos para foo.\n",
        );
        site.write(
            "content/docs/user/foo.en.md",
            "---\ntitle: How to foo\n---\n\nSteps for foo.\n",
        );
        site.write(
            "content/docs/user/_index.md",
            "---\ntitle: Usuario\n---\n\nPortada.\n",
        );
        site.write(
            "content/docs/user/vacia.md",
            "---\ntitle: Vacía\n---\n\n  \n",
        );
        site.write("content/docs/user/logo.png", "no es markdown");
        site.write(
            "content/docs/devs/anidada/bar.md",
            "---\ntitle: Bar\n---\n\nTexto de bar.\n",
        );
        site.write("content/blog/otro.md", "---\ntitle: Fuera\n---\n\nNo va.\n");
        let out = site.0.join("out");

        let summary = run(&Args {
            website: site.0.clone(),
            out: out.clone(),
            sections: strings(DEFAULT_SECTIONS),
        })
        .unwrap();

        let mut names: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "docs-devs-anidada-bar.es.md",
                "docs-user-foo.en.md",
                "docs-user-foo.es.md"
            ]
        );
        assert_eq!(summary.files, 3);
        let foo = std::fs::read_to_string(out.join("docs-user-foo.es.md")).unwrap();
        assert_eq!(
            foo,
            "---\ntitle: Cómo hacer foo\nsource: https://os.vasak.net.ar/docs/user/foo/\n---\n\nResumen de foo.\n\nPasos para foo.\n"
        );
        let foo_en = std::fs::read_to_string(out.join("docs-user-foo.en.md")).unwrap();
        assert!(foo_en.contains("source: https://os.vasak.net.ar/en/docs/user/foo/\n"));
        assert_eq!(
            summary.bytes,
            foo.len()
                + foo_en.len()
                + std::fs::metadata(out.join("docs-devs-anidada-bar.es.md"))
                    .unwrap()
                    .len() as usize
        );
    }

    #[test]
    fn run_con_una_seccion_explicita_solo_toma_esa_y_avisa_de_la_que_no_existe() {
        let site = Tmp::new();
        site.write("content/docs/user/a.md", "---\ntitle: A\n---\n\nTexto a.\n");
        site.write("content/docs/devs/b.md", "---\ntitle: B\n---\n\nTexto b.\n");
        let out = site.0.join("out");
        let summary = run(&Args {
            website: site.0.clone(),
            out: out.clone(),
            sections: strings(&["docs/user", "docs/inexistente"]),
        })
        .unwrap();
        assert_eq!(summary.files, 1);
        assert!(out.join("docs-user-a.es.md").is_file());
        assert!(!out.join("docs-devs-b.es.md").exists());
    }

    #[test]
    fn run_sin_la_carpeta_content_da_error_de_no_encontrado() {
        let site = Tmp::new();
        let error = run(&Args {
            website: site.0.clone(),
            out: site.0.join("out"),
            sections: strings(DEFAULT_SECTIONS),
        })
        .err()
        .expect("debe fallar");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(error.to_string().contains("content"));
        assert!(!site.0.join("out").exists(), "no debe crear la salida");
    }

    // ── Argumentos y helpers ──

    #[test]
    fn los_argumentos_toman_las_secciones_por_omision_o_las_pedidas() {
        let args = Args::parse(&strings(&["--website", "w", "--out", "o"])).unwrap();
        assert_eq!(args.website, PathBuf::from("w"));
        assert_eq!(args.out, PathBuf::from("o"));
        assert_eq!(args.sections, ["docs/user", "docs/devs"]);
        let args = Args::parse(&strings(&[
            "--section",
            "docs/user",
            "--out",
            "o",
            "--website",
            "w",
        ]))
        .unwrap();
        assert_eq!(args.sections, ["docs/user"]);
    }

    #[test]
    fn los_argumentos_invalidos_dan_un_motivo() {
        let motivo = |a: &[&str]| Args::parse(&strings(a)).err().unwrap();
        assert!(motivo(&["--out", "o"]).contains("--website"));
        assert!(motivo(&["--website", "w"]).contains("--out"));
        assert!(motivo(&["--website"]).contains("--website"));
        assert!(motivo(&["--out"]).contains("--out"));
        assert!(motivo(&["--section"]).contains("--section"));
        assert!(motivo(&["--raro"]).contains("--raro"));
    }

    #[test]
    fn el_front_matter_de_hugo_se_separa_con_bom_crlf_y_sin_cierre() {
        let (front, body) = split_front_matter("\u{feff}---\r\ntitle: x\r\n---\r\ncuerpo");
        assert_eq!(front, "title: x\r\n");
        assert_eq!(body, "cuerpo");
        assert_eq!(split_front_matter("sin front"), ("", "sin front"));
        let sin_cierre = "---\ntitle: x\ncuerpo";
        assert_eq!(split_front_matter(sin_cierre), ("", sin_cierre));
    }

    #[test]
    fn el_titulo_de_reserva_es_el_slug_y_front_value_no_confunde_claves() {
        let doc = convert_page(
            Path::new("docs/user/mi-guia.en.md"),
            "---\nweight: 2\n---\n\nSólo texto.\n",
        )
        .unwrap();
        assert!(doc.text.starts_with(
            "---\ntitle: mi-guia\nsource: https://os.vasak.net.ar/en/docs/user/mi-guia/\n---"
        ));
        // `title_extra` no es `title`.
        assert_eq!(
            front_value("title_extra: x\ntitle: y", "title").as_deref(),
            Some("y")
        );
        assert_eq!(front_value("weight: 1", "title"), None);
        assert_eq!(slug_of(Path::new("a/b.md")), "b");
    }

    #[test]
    fn una_pagina_sin_cuerpo_pero_con_descripcion_igual_se_convierte() {
        let raw = "---\ntitle: T\ndescription: Sólo resumen.\n---\n";
        let doc = convert_page(Path::new("docs/user/x.md"), raw).unwrap();
        assert!(doc.text.ends_with("\n\nSólo resumen.\n"));
    }
    // ── Borradores, leaf bundles, valores vacíos y colisiones ──

    #[test]
    fn un_borrador_no_genera_documento() {
        let con = |draft: &str| format!("---\ntitle: T\n{draft}---\n\nTexto.\n");
        let path = Path::new("docs/user/x.md");
        assert!(convert_page(path, &con("draft: true\n")).is_none());
        assert!(convert_page(path, &con("draft: TRUE\n")).is_none());
        assert!(convert_page(path, &con("draft: \"True\"\n")).is_none());
        assert!(convert_page(path, &con("draft: false\n")).is_some());
        assert!(convert_page(path, &con("")).is_some());
    }

    #[test]
    fn un_leaf_bundle_publica_la_url_sin_index() {
        let (lang, url) = page_url(Path::new("docs/user/errors/index.md"));
        assert_eq!(lang, "es");
        assert_eq!(url, "https://os.vasak.net.ar/docs/user/errors/");
        let (lang, url) = page_url(Path::new("docs/user/errors/index.en.md"));
        assert_eq!(lang, "en");
        assert_eq!(url, "https://os.vasak.net.ar/en/docs/user/errors/");
        // Una página que se llama distinto sigue igual.
        let (_, url) = page_url(Path::new("docs/user/reindex.md"));
        assert_eq!(url, "https://os.vasak.net.ar/docs/user/reindex/");
    }

    #[test]
    fn front_value_ignora_valores_vacios_y_escalares_de_bloque() {
        for indicator in [">", "|", ">-", "|-", ">+", "|+"] {
            assert_eq!(
                front_value(&format!("description: {indicator}"), "description"),
                None,
                "{indicator}"
            );
        }
        assert_eq!(front_value("title:  ", "title"), None);
        assert_eq!(front_value("title:", "title"), None);
        assert_eq!(front_value("title: Hola", "title").as_deref(), Some("Hola"));
        // Con un escalar de bloque, el título cae a la reserva (el slug).
        let doc = convert_page(
            Path::new("docs/user/guia.md"),
            "---\ntitle: >\n  Largo\n---\n\nTexto.\n",
        )
        .unwrap();
        assert!(doc.text.starts_with("---\ntitle: guia\n"), "{}", doc.text);
    }

    #[test]
    fn dos_paginas_que_aplanan_al_mismo_nombre_no_se_pisan() {
        let site = Tmp::new();
        // `a/b.md` y `a-b.md` aplanan los dos a `docs-user-a-b.es.md`.
        site.write(
            "content/docs/user/a/b.md",
            "---\ntitle: Primera\n---\n\nUno.\n",
        );
        site.write(
            "content/docs/user/a-b.md",
            "---\ntitle: Segunda\n---\n\nDos.\n",
        );
        let out = site.0.join("out");
        let summary = run(&Args {
            website: site.0.clone(),
            out: out.clone(),
            sections: strings(&["docs/user"]),
        })
        .unwrap();
        assert_eq!(summary.files, 1, "la segunda debe saltearse");
        let names: Vec<_> = std::fs::read_dir(&out).unwrap().collect();
        assert_eq!(names.len(), 1);
        let text = std::fs::read_to_string(out.join("docs-user-a-b.es.md")).unwrap();
        assert_eq!(summary.bytes, text.len());
    }
}
