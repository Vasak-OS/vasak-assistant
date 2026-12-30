//! Pruebas de la habilidad de ayuda: el índice BM25, la carga del corpus desde una
//! carpeta real y la herramienta `search_help`. Todo en memoria o en una carpeta
//! temporal: nada toca el home ni la red.

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};

use super::*;

fn doc(title: &str, source: &str, body: &str) -> HelpDoc {
    HelpDoc {
        title: title.into(),
        source: source.into(),
        body: body.into(),
    }
}

/// Un corpus chico con temas bien distintos, para que el orden sea inequívoco.
fn sample_corpus() -> HelpCorpus {
    HelpCorpus::from_docs(vec![
        doc(
            "Conectar una cuenta de Google",
            "https://vasak.example/docs/cuentas-google",
            "Abrí Configuración y elegí Cuentas.\n\
             Tocá Agregar cuenta de Google e iniciá sesión con tu usuario.\n\
             Después elegí qué sincronizar: correo, calendario y contactos.",
        ),
        doc(
            "Cambiar el fondo de pantalla",
            "https://vasak.example/docs/fondo",
            "Abrí Configuración y andá a Apariencia.\n\
             Elegí una imagen de la galería como fondo de pantalla.",
        ),
        doc(
            "Conectar una impresora",
            "docs/impresoras.md",
            "Enchufá la impresora y abrí Configuración, sección Impresoras.\n\
             El sistema la detecta sola.",
        ),
    ])
}

fn skill_with(corpus: HelpCorpus) -> HelpSkill {
    HelpSkill::new(Arc::new(corpus))
}

fn ctx() -> SkillCtx {
    SkillCtx {
        conversation_id: "c".into(),
    }
}

async fn call_search(skill: &HelpSkill, args: Value) -> Result<Value, Error> {
    match skill.call("search_help", &args, &ctx()).await? {
        ToolOutcome::Result(text) => Ok(serde_json::from_str(&text).unwrap()),
        _ => panic!("search_help debió devolver un resultado"),
    }
}

// ── Criterio de aceptación 1: recuperación con cita ─────────────────────────────

#[test]
fn la_busqueda_devuelve_primero_el_documento_relevante_con_su_cita() {
    let hits = sample_corpus().search("agrego mi cuenta Google", 3);
    assert!(!hits.is_empty());
    // El orden importa: un índice que devolviera todo sin rankear fallaría acá.
    assert_eq!(hits[0].title, "Conectar una cuenta de Google");
    assert_eq!(hits[0].source, "https://vasak.example/docs/cuentas-google");
    assert!(
        hits[0].snippet.contains("Agregar cuenta de Google"),
        "el extracto debe traer el pasaje relevante: {}",
        hits[0].snippet
    );
    assert!(hits[0].score > 0.0);
    // El fondo de pantalla no comparte ningún término con la consulta.
    assert!(hits
        .iter()
        .all(|h| h.title != "Cambiar el fondo de pantalla"));
}

#[tokio::test]
async fn la_herramienta_devuelve_title_source_y_snippet_del_mejor_pasaje() {
    let skill = skill_with(sample_corpus());
    let out = call_search(&skill, json!({"query": "cambiar fondo de pantalla"}))
        .await
        .unwrap();
    let first = &out["results"][0];
    assert_eq!(first["title"], "Cambiar el fondo de pantalla");
    assert_eq!(first["source"], "https://vasak.example/docs/fondo");
    assert!(first["snippet"]
        .as_str()
        .unwrap()
        .contains("fondo de pantalla"));
    // Sólo viajan los tres campos citables; el puntaje no.
    assert_eq!(first.as_object().unwrap().len(), 3);
    // Las claves viejas en español ya no viajan.
    assert!(out.get("resultados").is_none());
}

// ── Criterio de aceptación 2: ausencia sin invención ────────────────────────────

#[test]
fn una_consulta_ajena_al_corpus_no_devuelve_nada() {
    let hits = sample_corpus().search("milanesas napolitanas receta", 5);
    assert!(hits.is_empty(), "no debe inventar un pasaje: {hits:?}");
}

#[tokio::test]
async fn la_herramienta_devuelve_results_vacio_si_la_documentacion_no_lo_cubre() {
    let skill = skill_with(sample_corpus());
    let out = call_search(&skill, json!({"query": "milanesas napolitanas receta"}))
        .await
        .unwrap();
    assert_eq!(out, json!({"results": []}));
}

// ── BM25 ────────────────────────────────────────────────────────────────────────

#[test]
fn el_documento_con_mas_coincidencias_rankea_antes() {
    let corpus = HelpCorpus::from_docs(vec![
        doc("Uno", "u", "bluetooth y nada más sobre el tema"),
        doc(
            "Dos",
            "d",
            "bluetooth bluetooth bluetooth parear auriculares bluetooth",
        ),
        doc("Tres", "t", "sonido y volumen"),
    ]);
    let hits = corpus.search("bluetooth auriculares", 5);
    let titles: Vec<_> = hits.iter().map(|h| h.title.as_str()).collect();
    assert_eq!(titles, ["Dos", "Uno"]);
    assert!(hits[0].score > hits[1].score);
}

#[test]
fn un_termino_en_mas_de_la_mitad_de_los_documentos_sigue_sumando() {
    // «sistema» está en los tres documentos: el idf con `+1` no se vuelve negativo.
    let corpus = HelpCorpus::from_docs(vec![
        doc("A", "a", "sistema"),
        doc("B", "b", "sistema"),
        doc("C", "c", "sistema"),
    ]);
    let hits = corpus.search("sistema", 5);
    assert_eq!(hits.len(), 3);
    assert!(hits.iter().all(|h| h.score > 0.0));
}

#[test]
fn a_igual_puntaje_se_ordena_por_titulo() {
    let corpus = HelpCorpus::from_docs(vec![
        doc("Zeta", "z", "tema común"),
        doc("Alfa", "a", "tema común"),
    ]);
    let titles: Vec<_> = corpus
        .search("tema", 5)
        .into_iter()
        .map(|h| h.title)
        .collect();
    assert_eq!(titles, ["Alfa", "Zeta"]);
}

#[test]
fn el_limite_recorta_la_cantidad_de_pasajes() {
    let docs = (0..6)
        .map(|i| doc(&format!("Doc {i}"), &format!("d{i}"), "ayuda general"))
        .collect();
    let corpus = HelpCorpus::from_docs(docs);
    assert_eq!(corpus.search("ayuda", 2).len(), 2);
    assert_eq!(corpus.search("ayuda", 10).len(), 6);
}

#[test]
fn una_consulta_vacia_o_un_corpus_vacio_no_devuelven_nada() {
    assert!(sample_corpus().search("", 3).is_empty());
    assert!(sample_corpus().search("   ¿?!", 3).is_empty());
    let empty = HelpCorpus::from_docs(vec![]);
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(empty.search("cuenta", 3).is_empty());
}

#[test]
fn los_documentos_sin_terminos_se_descartan_al_indexar() {
    let corpus = HelpCorpus::from_docs(vec![
        doc("", "vacío", "   \n ¿?! --- "),
        doc("Con texto", "ok", "algo útil"),
    ]);
    assert_eq!(corpus.len(), 1);
    assert!(!corpus.is_empty());
}

#[test]
fn el_titulo_tambien_se_indexa() {
    let corpus = HelpCorpus::from_docs(vec![doc("Impresoras", "i", "enchufá el cable")]);
    let hits = corpus.search("impresoras", 3);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source, "i");
}

// ── tokens ──────────────────────────────────────────────────────────────────────

#[test]
fn los_terminos_pliegan_diacriticos_y_mayusculas() {
    assert_eq!(
        tokens("Configuración, ¡RÁPIDA!"),
        ["configuracion", "rapida"]
    );
    let corpus = HelpCorpus::from_docs(vec![doc("Ajustes", "a", "La configuración del sistema")]);
    assert_eq!(corpus.search("CONFIGURACION", 3).len(), 1);
    assert_eq!(corpus.search("configuración", 3).len(), 1);
}

// ── snippet_for y truncate_chars ────────────────────────────────────────────────

#[test]
fn el_extracto_elige_la_linea_con_mas_terminos() {
    let body = "Introducción general.\n\nPrimero abrí la app.\nLuego elegí cuenta y sincronizar calendario.\nFin.";
    let terms = tokens("cuenta calendario");
    assert_eq!(
        snippet_for(body, &terms),
        "Luego elegí cuenta y sincronizar calendario."
    );
}

#[test]
fn el_extracto_sin_coincidencias_cae_a_la_primera_linea_con_texto() {
    let terms = tokens("zzz");
    assert_eq!(
        snippet_for("\n\n  Primera línea\nSegunda", &terms),
        "Primera línea"
    );
    assert_eq!(snippet_for("", &terms), "");
}

#[test]
fn a_igualdad_de_coincidencias_el_extracto_es_la_primera_linea() {
    let terms = tokens("cuenta");
    assert_eq!(snippet_for("una cuenta\notra cuenta", &terms), "una cuenta");
}

#[test]
fn truncate_chars_no_corta_lo_corto_y_agrega_puntos_suspensivos_al_cortar() {
    assert_eq!(truncate_chars("hola", 10), "hola");
    assert_eq!(truncate_chars("hola", 4), "hola");
    assert_eq!(truncate_chars("hola mundo", 5), "hola…");
}

#[test]
fn truncate_chars_corta_en_limite_de_caracter_con_multibyte() {
    // «ñ» y «é» miden dos bytes y el emoji cuatro: cortar por byte entraría en pánico.
    assert_eq!(truncate_chars("añoéé🙂🙂🙂", 4), "añoé…");
    assert_eq!(truncate_chars("🙂🙂🙂🙂", 2), "🙂🙂…");
    assert_eq!(truncate_chars("🙂🙂", 2), "🙂🙂");
}

#[test]
fn un_extracto_largo_se_recorta_al_tope() {
    let long = "palabra ".repeat(200);
    let hits = HelpCorpus::from_docs(vec![doc("Largo", "l", &long)]).search("palabra", 1);
    // El tope es SNIPPET_CHARS más el «…» del corte (la ventana no pasa de eso).
    let count = hits[0].snippet.chars().count();
    assert!(
        (SNIPPET_CHARS..=SNIPPET_CHARS + 2).contains(&count),
        "{count}"
    );
    assert!(hits[0].snippet.ends_with('…'));
}

// ── Front matter y parse_doc ────────────────────────────────────────────────────

#[test]
fn el_front_matter_da_titulo_y_fuente() {
    let raw = "---\ntitle: Mi título\nsource: https://x.org/a\n---\nCuerpo del doc\n";
    let parsed = parse_doc(raw, Path::new("sub/a.md"));
    assert_eq!(parsed.title, "Mi título");
    assert_eq!(parsed.source, "https://x.org/a");
    assert_eq!(parsed.body, "Cuerpo del doc");
}

#[test]
fn sin_front_matter_el_titulo_es_el_primer_encabezado_y_la_fuente_la_ruta() {
    let raw = "texto previo\n## Cómo se hace\nCuerpo";
    let parsed = parse_doc(raw, Path::new("guias/hacer.md"));
    assert_eq!(parsed.title, "Cómo se hace");
    assert_eq!(parsed.source, "guias/hacer.md");
    assert_eq!(parsed.body, raw);
}

#[test]
fn sin_titulo_ni_encabezado_el_titulo_es_el_nombre_del_archivo() {
    let parsed = parse_doc("solo texto", Path::new("guias/instalar-apps.md"));
    assert_eq!(parsed.title, "instalar-apps");
}

#[test]
fn un_titulo_o_fuente_vacios_en_el_front_matter_caen_a_los_valores_por_omisión() {
    let raw = "---\ntitle:\nsource:   \n---\n# Encabezado\ncuerpo";
    let parsed = parse_doc(raw, Path::new("a/b.md"));
    assert_eq!(parsed.title, "Encabezado");
    assert_eq!(parsed.source, "a/b.md");
}

#[test]
fn un_encabezado_vacio_no_cuenta_como_titulo() {
    assert_eq!(first_heading("#\n##   \ntexto"), None);
    assert_eq!(first_heading("# Hola"), Some("Hola".into()));
}

#[test]
fn el_bom_inicial_no_rompe_el_front_matter() {
    let raw = "\u{feff}---\ntitle: Con BOM\n---\ncuerpo";
    let (front, body) = split_front_matter(raw);
    assert_eq!(front, "title: Con BOM\n");
    assert_eq!(body, "cuerpo");
}

#[test]
fn el_front_matter_con_saltos_de_linea_windows_se_reconoce() {
    let raw = "---\r\ntitle: Win\r\n---\r\ncuerpo";
    let parsed = parse_doc(raw, Path::new("w.md"));
    assert_eq!(parsed.title, "Win");
    assert_eq!(parsed.body, "cuerpo");
}

#[test]
fn un_front_matter_sin_cierre_se_trata_todo_como_cuerpo() {
    let raw = "---\ntitle: Sin cierre\nmás texto";
    let (front, body) = split_front_matter(raw);
    assert_eq!(front, "");
    assert_eq!(body, raw);
}

// ── from_dir ────────────────────────────────────────────────────────────────────

/// Un directorio temporal único que se borra al soltarlo.
struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vasak-help-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn from_dir_carga_los_md_de_las_subcarpetas_con_titulo_y_cita() {
    let dir = Tmp::new();
    let root = dir.path();
    write(
        root,
        "cuentas/google.md",
        "---\ntitle: Cuenta de Google\nsource: https://vasak.example/google\n---\nAgregá tu cuenta de Google en Configuración.",
    );
    write(
        root,
        "apariencia/fondo.md",
        "# Cambiar el fondo\nElegí una imagen como fondo.",
    );
    write(
        root,
        "sin-titulo.md",
        "Instalar aplicaciones desde la tienda.",
    );
    write(root, "notas.txt", "cuenta de google en un archivo ignorado");

    let corpus = HelpCorpus::from_dir(root).unwrap();
    // El `.txt` no entra.
    assert_eq!(corpus.len(), 3);

    let google = corpus.search("cuenta de Google", 3);
    assert_eq!(google[0].title, "Cuenta de Google");
    assert_eq!(google[0].source, "https://vasak.example/google");
    assert!(google.iter().all(|h| !h.source.ends_with(".txt")));

    let fondo = corpus.search("fondo", 3);
    assert_eq!(fondo[0].title, "Cambiar el fondo");
    assert_eq!(
        fondo[0].source,
        Path::new("apariencia").join("fondo.md").to_string_lossy()
    );

    let tienda = corpus.search("tienda", 3);
    assert_eq!(tienda[0].title, "sin-titulo");
    assert_eq!(tienda[0].source, "sin-titulo.md");
}

#[test]
fn from_dir_con_una_carpeta_inexistente_da_un_corpus_vacio_sin_error() {
    let dir = Tmp::new();
    let corpus = HelpCorpus::from_dir(&dir.path().join("no-existe")).unwrap();
    assert!(corpus.is_empty());
}

#[test]
fn from_dir_sobre_un_archivo_en_vez_de_una_carpeta_es_un_error() {
    let dir = Tmp::new();
    write(dir.path(), "a.md", "texto");
    assert!(HelpCorpus::from_dir(&dir.path().join("a.md")).is_err());
}

#[test]
fn from_dir_saltea_un_archivo_que_no_es_utf8_y_indexa_el_resto() {
    let dir = Tmp::new();
    write(dir.path(), "bueno.md", "contenido válido sobre impresoras");
    fs::write(dir.path().join("malo.md"), [0xff, 0xfe, 0xfd]).unwrap();
    let corpus = HelpCorpus::from_dir(dir.path()).unwrap();
    assert_eq!(corpus.len(), 1);
    assert_eq!(corpus.search("impresoras", 3).len(), 1);
}

#[test]
fn from_dir_es_deterministico_por_ruta() {
    let dir = Tmp::new();
    write(dir.path(), "b.md", "# Igual\ntema");
    write(dir.path().join("x").as_path(), "a.md", "# Igual\ntema");
    let first = HelpCorpus::from_dir(dir.path()).unwrap().search("tema", 5);
    let second = HelpCorpus::from_dir(dir.path()).unwrap().search("tema", 5);
    let sources = |hits: &[HelpHit]| hits.iter().map(|h| h.source.clone()).collect::<Vec<_>>();
    assert_eq!(sources(&first), sources(&second));
}

// ── HelpSkill ───────────────────────────────────────────────────────────────────

#[test]
fn la_habilidad_declara_dominio_sin_permiso_y_su_herramienta() {
    let skill = skill_with(sample_corpus());
    assert_eq!(skill.domain(), DOMAIN_HELP);
    assert_eq!(skill.permission(), "");
    let tools = skill.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "search_help");
}

#[tokio::test]
async fn probe_es_verdadero_con_corpus_y_falso_sin_el() {
    assert!(skill_with(sample_corpus()).probe().await);
    assert!(!skill_with(HelpCorpus::from_docs(vec![])).probe().await);
}

#[tokio::test]
async fn una_herramienta_desconocida_da_argumentos_invalidos() {
    let skill = skill_with(sample_corpus());
    let result = skill.call("borrar_todo", &json!({}), &ctx()).await;
    assert!(matches!(result, Err(Error::InvalidArgs(_))));
}

#[tokio::test]
async fn search_help_sin_query_da_error() {
    let skill = skill_with(sample_corpus());
    let result = skill.call("search_help", &json!({}), &ctx()).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn el_limit_de_la_herramienta_se_recorta_entre_1_y_5_y_por_omision_es_3() {
    let docs = (0..8)
        .map(|i| doc(&format!("Doc {i}"), &format!("d{i}"), "ayuda general"))
        .collect();
    let skill = skill_with(HelpCorpus::from_docs(docs));
    let count = |args: Value| {
        let skill = &skill;
        async move {
            call_search(skill, args).await.unwrap()["results"]
                .as_array()
                .unwrap()
                .len()
        }
    };
    assert_eq!(count(json!({"query": "ayuda"})).await, 3);
    assert_eq!(count(json!({"query": "ayuda", "limit": 100})).await, 5);
    assert_eq!(count(json!({"query": "ayuda", "limit": 0})).await, 1);
    assert_eq!(count(json!({"query": "ayuda", "limit": 2})).await, 2);
}

// ── Palabras funcionales (stopwords) ────────────────────────────────────────────

#[test]
fn las_palabras_funcionales_no_cuentan_como_termino() {
    assert!(tokens("cómo de la una y el").is_empty());
    assert!(tokens("how to do the").is_empty());
    // Los términos de contenido sobreviven, con diacríticos plegados.
    assert_eq!(tokens("cómo de Google"), ["google"]);
    assert_eq!(tokens("la Configuración"), ["configuracion"]);
}

#[test]
fn una_pregunta_natural_con_palabras_funcionales_no_matchea_un_doc_ajeno() {
    // Sin ningún doc de cuentas: antes, el «de»/«mi»/«cómo» arrastraba docs ajenos.
    let corpus = HelpCorpus::from_docs(vec![
        doc(
            "Cambiar el fondo de pantalla",
            "https://vasak.example/docs/fondo",
            "Abrí Configuración y andá a Apariencia.\n\
             Elegí una imagen de la galería como fondo de pantalla.",
        ),
        doc(
            "Conectar una impresora",
            "docs/impresoras.md",
            "Enchufá la impresora y abrí Configuración, sección Impresoras.",
        ),
    ]);
    assert!(corpus
        .search("cómo agrego mi cuenta de Google", 3)
        .is_empty());
    assert!(corpus
        .search("receta de milanesas con una salsa", 3)
        .is_empty());
}

#[test]
fn una_consulta_solo_de_palabras_funcionales_no_devuelve_nada() {
    assert!(sample_corpus().search("cómo de la una y el", 3).is_empty());
}

// ── El seed embebido (sin carpeta instalada ni variable de entorno) ─────────────

#[test]
fn el_seed_embebido_trae_documentos_con_url_publica() {
    let corpus = HelpCorpus::from_embedded_seed();
    assert!(!corpus.is_empty(), "el seed no puede estar vacío");
    // Hay español (raíz) e inglés (`/en/`) del sitio publicado.
    let hits = corpus.search("logs registros monitor del sistema", corpus.len());
    assert!(hits
        .iter()
        .any(|h| h.source.starts_with("https://os.vasak.net.ar/docs/user/")));
    // La búsqueda colapsa las variantes de idioma de la misma página, así que el
    // inglés se comprueba sobre los documentos indexados, no sobre los resultados.
    assert!(corpus.docs.iter().any(|d| d
        .doc
        .source
        .starts_with("https://os.vasak.net.ar/en/docs/user/")));
    // Ninguna cita cae a una ruta de archivo: todas traen su `source` del front matter.
    assert!(hits
        .iter()
        .all(|h| h.source.starts_with("https://os.vasak.net.ar/")));
}

#[test]
fn una_pregunta_real_sobre_el_seed_cita_la_pagina_publica_de_la_guia() {
    let corpus = HelpCorpus::from_embedded_seed();
    let hits = corpus.search("el escritorio no arranca", 3);
    assert!(!hits.is_empty());
    assert!(
        hits[0]
            .source
            .starts_with("https://os.vasak.net.ar/docs/user/"),
        "{:?}",
        hits[0]
    );
    assert!(hits[0].source.ends_with('/'));
    assert!(!hits[0].snippet.is_empty());
    let logs = corpus.search("ver los registros del sistema", 3);
    assert!(logs
        .iter()
        .any(|h| h.source == "https://os.vasak.net.ar/docs/user/logs/"));
}

#[test]
fn el_seed_no_inventa_una_respuesta_para_un_tema_ajeno() {
    assert!(HelpCorpus::from_embedded_seed()
        .search("receta de milanesas napolitanas", 3)
        .is_empty());
}

#[tokio::test]
async fn la_habilidad_con_el_seed_busca_y_cita_por_la_herramienta() {
    let skill = skill_with(HelpCorpus::from_embedded_seed());
    assert!(skill.probe().await);
    let out = call_search(&skill, json!({"query": "el escritorio no arranca"}))
        .await
        .unwrap();
    let fuente = out["results"][0]["source"].as_str().unwrap();
    assert!(
        fuente.starts_with("https://os.vasak.net.ar/docs/user/"),
        "{fuente}"
    );
}

// ── Extracto: encabezado + prosa, ventana centrada ──────────────────────────────

#[test]
fn si_matchea_el_encabezado_el_extracto_trae_la_prosa_que_le_sigue() {
    let corpus = HelpCorpus::from_docs(vec![doc(
        "Cuentas",
        "c",
        "# Conectar cuenta de Google\n\nAbrí Configuración y elegí Cuentas. Agregá tu cuenta de Google.\n\n# Otra cosa\n\nNo va.",
    )]);
    let hits = corpus.search("conectar cuenta google", 1);
    let snippet = &hits[0].snippet;
    assert!(snippet.contains("Conectar cuenta de Google"), "{snippet}");
    assert!(
        snippet.contains("Configuración"),
        "falta la prosa: {snippet}"
    );
    assert!(snippet.contains("Cuentas"), "falta la prosa: {snippet}");
    assert!(
        !snippet.contains("No va"),
        "no debe cruzar al próximo encabezado: {snippet}"
    );
    assert!(!snippet.starts_with('#'), "{snippet}");
}

#[test]
fn el_extracto_de_encabezado_se_acota_al_tope() {
    let body = format!("# Titulo largo\n\n{}", "instrucción ".repeat(100));
    let snippet = snippet_for(&body, &tokens("titulo"));
    // El tope es SNIPPET_CHARS más el «…» del corte.
    assert!(
        snippet.chars().count() <= SNIPPET_CHARS + 1,
        "{}",
        snippet.chars().count()
    );
}

#[test]
fn un_encabezado_vacio_elegido_no_rompe_el_extracto() {
    let snippet = snippet_for("#\n\nPasos de la impresora.", &tokens("impresora"));
    assert!(snippet.contains("impresora"), "{snippet}");
}

#[test]
fn si_el_unico_match_pasa_el_tope_el_extracto_lo_conserva() {
    let line = format!(
        "{}Abrí Configuración para vincular una impresora.",
        "Introducción. ".repeat(40)
    );
    assert!(line.chars().count() > SNIPPET_CHARS);
    let corpus = HelpCorpus::from_docs(vec![doc("Largo", "l", &line)]);
    let hits = corpus.search("impresora", 1);
    let snippet = &hits[0].snippet;
    assert!(
        snippet.contains("impresora"),
        "se perdió el término: {snippet}"
    );
    assert!(
        snippet.chars().count() <= SNIPPET_CHARS + 2,
        "{}",
        snippet.chars().count()
    );
    assert!(snippet.starts_with('…'), "{snippet}");
}

#[test]
fn window_around_marca_los_bordes_recortados() {
    let text: String = ('a'..='z').cycle().take(1000).collect();
    // Al medio: recorta a los dos lados.
    let mid = window_around(&text, 500, 100);
    assert!(mid.starts_with('…') && mid.ends_with('…'), "{mid}");
    assert_eq!(mid.chars().count(), 102);
    // Al inicio: sin «…» adelante.
    let head = window_around(&text, 3, 100);
    assert!(!head.starts_with('…') && head.ends_with('…'), "{head}");
    // Al final: se ajusta para llenar la ventana y sin «…» atrás.
    let tail = window_around(&text, 998, 100);
    assert!(tail.starts_with('…') && !tail.ends_with('…'), "{tail}");
    assert_eq!(tail.chars().count(), 101);
    // Entra completo: tal cual.
    assert_eq!(window_around("corto", 2, 100), "corto");
}

#[test]
fn match_char_offset_cuenta_caracteres_y_no_bytes() {
    let terms = tokens("impresora");
    assert_eq!(match_char_offset("ñandú y la impresora", &terms), Some(11));
    assert_eq!(match_char_offset("nada que ver", &terms), None);
    assert_eq!(match_char_offset("la impresora", &terms), Some(3));
}

// ── Dedup de variantes de idioma ────────────────────────────────────────────────

#[test]
fn canonical_source_colapsa_la_variante_inglesa_y_el_sufijo_de_idioma() {
    assert_eq!(
        canonical_source("https://os.vasak.net.ar/docs/user/errors/"),
        canonical_source("https://os.vasak.net.ar/en/docs/user/errors/")
    );
    assert_eq!(canonical_source("docs/x.en"), canonical_source("docs/x.es"));
    assert_ne!(
        canonical_source("https://os.vasak.net.ar/docs/user/errors/"),
        canonical_source("https://os.vasak.net.ar/docs/user/logs/")
    );
}

#[test]
fn las_variantes_es_y_en_de_la_misma_pagina_no_gastan_el_limite() {
    let corpus = HelpCorpus::from_docs(vec![
        doc(
            "Errores del escritorio",
            "https://os.vasak.net.ar/docs/user/errors/",
            "journalctl muestra el diario del sistema cuando el escritorio falla.",
        ),
        doc(
            "Desktop errors",
            "https://os.vasak.net.ar/en/docs/user/errors/",
            "journalctl shows the system journal when the desktop fails journalctl.",
        ),
        doc(
            "Registros",
            "https://os.vasak.net.ar/docs/user/logs/",
            "Usá journalctl para leer los registros de un servicio; también podés \
             filtrar por unidad, por prioridad y por rango de fechas desde la terminal.",
        ),
    ]);
    let hits = corpus.search("journalctl", 2);
    assert_eq!(hits.len(), 2, "{hits:?}");
    let pages: HashSet<String> = hits.iter().map(|h| canonical_source(&h.source)).collect();
    assert_eq!(
        pages.len(),
        2,
        "devolvió dos variantes de la misma página: {hits:?}"
    );
}

// ── Términos repetidos ──────────────────────────────────────────────────────────

#[test]
fn un_termino_repetido_en_la_consulta_no_multiplica_el_puntaje() {
    let corpus = HelpCorpus::from_docs(vec![
        doc("Registros", "r", "Los logs del sistema."),
        doc("Otra", "o", "Nada relacionado con eso."),
    ]);
    let once = corpus.search("logs", 1)[0].score;
    let thrice = corpus.search("logs logs logs", 1)[0].score;
    assert!(once > 0.0);
    assert!((once - thrice).abs() < f64::EPSILON, "{once} vs {thrice}");
}

// ── Subcarpetas ilegibles ───────────────────────────────────────────────────────

#[cfg(unix)]
#[test]
fn from_dir_con_una_subcarpeta_ilegible_indexa_el_resto() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Tmp::new();
    write(tmp.path(), "ok.md", "# Legible\n\nTexto de impresora.");
    write(tmp.path(), "cerrada/oculta.md", "# Oculta\n\nTexto.");
    let closed = tmp.path().join("cerrada");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    // Como root el modo 000 no bloquea la lectura: la prueba no probaría nada.
    let blocks = fs::read_dir(&closed).is_err();
    let result = HelpCorpus::from_dir(tmp.path());
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    if !blocks {
        eprintln!("se saltea: el entorno ignora los permisos (¿root?)");
        return;
    }
    let corpus = result.expect("una subcarpeta ilegible no debe tumbar el corpus");
    assert_eq!(corpus.search("impresora", 5).len(), 1);
}

// ── Invariante del permiso vacío ────────────────────────────────────────────────

#[test]
fn solo_la_ayuda_tiene_permiso_vacio_y_ninguna_constante_de_permiso_lo_es() {
    use crate::skills::{
        PERMISSION_CALENDAR, PERMISSION_CONTACTS, PERMISSION_DIAGNOSTICS, PERMISSION_EMAIL,
        PERMISSION_FILES, PERMISSION_LOGS, PERMISSION_STATUS, PERMISSION_WEB,
    };
    let all = [
        PERMISSION_EMAIL,
        PERMISSION_CALENDAR,
        PERMISSION_CONTACTS,
        PERMISSION_FILES,
        PERMISSION_WEB,
        PERMISSION_LOGS,
        PERMISSION_STATUS,
        PERMISSION_DIAGNOSTICS,
    ];
    for permission in all {
        assert!(
            !permission.is_empty(),
            "un permiso vacío saltea la comprobación"
        );
    }
    assert_eq!(skill_with(sample_corpus()).permission(), "");
}
