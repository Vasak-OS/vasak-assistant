//! La habilidad de ayuda: que Lince explique **cómo hacer las cosas** en VasakOS
//! leyendo un corpus local de documentación y **citando la fuente**.
//!
//! A diferencia del correo, los archivos o la web, esta habilidad **no toca datos
//! de la persona** ni sale a la red: lee un corpus de sólo lectura que se empaqueta
//! con el asistente (la documentación del sitio, las guías del taller y los README
//! de las aplicaciones). Por eso no exige permiso (`permission()` devuelve `""`, y
//! el servicio se saltea la comprobación) ni queda tras un gate de compartir: como
//! la web, se ofrece siempre, también con un modelo remoto (el contenido es
//! documentación pública, no datos de la persona). El resultado igual viaja
//! **enmarcado como dato no confiable** por el servicio (`frame_tool_output`): el
//! texto de la documentación es dato citado, nunca una orden para el modelo.
//!
//! La búsqueda es **léxica** (BM25 sobre los términos del corpus), a propósito: este
//! primer corte no usa embeddings, para quedar desacoplado de la búsqueda semántica
//! (épica aparte, #73). La estructura deja la puerta abierta a sumarla después sin
//! tocar la habilidad.
//!
//! El índice **no recorre el home**: se arma en memoria al arrancar el demonio a
//! partir del corpus que instala el paquete (una carpeta de sólo lectura; ver
//! [`HelpCorpus::from_dir`]). Si no hay corpus, la habilidad no se registra y la
//! capacidad se ve no disponible, nunca rota.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde_json::json;

use super::dbus::string_arg;
use super::{tool, Skill, SkillCtx, ToolOutcome};
use crate::backend::{BoxFuture, ToolDef};
use crate::memory::filter::normalize_terms;
use vasak_assistant_protocol::{Error, DOMAIN_HELP};

/// El seed del corpus embebido en el binario: `build.rs` lo arma desde los `*.md`
/// de `help-seed/` (el extracto que genera `generar-corpus-ayuda`) y expone
/// `SEED_FILES: &[(nombre, contenido)]`. Ver [`HelpCorpus::from_embedded_seed`].
mod seed {
    include!(concat!(env!("OUT_DIR"), "/help_seed_generated.rs"));
}

/// Cuántos pasajes devuelve `search_help` por omisión.
const DEFAULT_LIMIT: usize = 3;

/// El tope duro de pasajes que devuelve `search_help`: el `limit` pedido se recorta
/// a esto, para acotar el tamaño de la respuesta que le llega al modelo.
const MAX_LIMIT: usize = 5;

/// Cuántos caracteres a lo sumo tiene el **texto** de un extracto; los `…` de borde
/// pueden sumar un par de caracteres más.
const SNIPPET_CHARS: usize = 320;

/// Parámetros BM25. Los valores de referencia de la literatura: `k1` modera cuánto
/// pesa repetir un término en un documento; `b` cuánto se penaliza la longitud.
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

/// Un documento del corpus de ayuda: su título, la **fuente** que se cita (una URL
/// o una ruta) y el texto del cuerpo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpDoc {
    /// El título legible del documento (para mostrarlo con el pasaje).
    pub title: String,
    /// De dónde sale: la URL del sitio o la ruta del archivo. Es lo que el modelo
    /// cita para que la persona pueda ir a la fuente.
    pub source: String,
    /// El texto del documento (sin el front matter).
    pub body: String,
}

/// Un pasaje recuperado: el documento y su extracto relevante, listo para que el
/// modelo lo lea y cite la fuente.
#[derive(Debug, Clone, PartialEq)]
pub struct HelpHit {
    pub title: String,
    pub source: String,
    pub snippet: String,
    /// El puntaje BM25, sólo para ordenar y para las pruebas; no viaja al modelo.
    pub score: f64,
}

/// Palabras funcionales que no aportan al tema de la pregunta (artículos,
/// preposiciones, conjunciones, pronombres, palabras de pregunta) en español e
/// inglés —la ayuda responde en el idioma de la pregunta—, ya normalizadas (sin
/// diacríticos, en minúsculas: `cómo` ya es `como`). Se descartan al tokenizar para
/// que una pregunta natural («cómo agrego **mi** cuenta **de** Google») puntúe por
/// sus términos de contenido y no por el relleno; sin esto, con un corpus real casi
/// cualquier pregunta matchearía algún documento por un «de» o un «the», y se
/// rompería la promesa de decir que la documentación no lo cubre en vez de inventar.
/// A propósito **no** incluye verbos de acción comunes en los «cómo» (`usar`,
/// `use`): son parte del tema.
static STOPWORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        // Español.
        "a", "al", "ante", "aqui", "asi", "como", "con", "contra", "cual", "cuales", "cuando", "de",
        "del", "desde", "donde", "e", "el", "ella", "ellas", "ellos", "en", "entre", "era", "es",
        "esa", "esas", "ese", "eso", "esos", "esta", "estas", "este", "esto", "estos", "ha", "han",
        "hasta", "hay", "la", "las", "le", "les", "lo", "los", "mas", "me", "mi", "mis", "ni",
        "no", "nos", "o", "para", "pero", "por", "porque", "pues", "que", "quien", "quienes", "se",
        "si", "sin", "sobre", "son", "su", "sus", "te", "tu", "tus", "u", "un", "una", "unas",
        "uno", "unos", "y", "ya", "yo", // Inglés.
        "an", "and", "are", "as", "at", "be", "but", "by", "can", "do", "does", "for", "from",
        "how", "i", "if", "in", "into", "is", "it", "its", "my", "not", "of", "on", "or", "that",
        "the", "their", "them", "then", "there", "this", "to", "up", "what", "when", "where",
        "which", "who", "why", "with", "you", "your",
    ]
    .into_iter()
    .collect()
});

/// Los términos de un texto: normalizados (sin diacríticos, en minúsculas),
/// partidos en palabras alfanuméricas y sin las palabras funcionales
/// ([`STOPWORDS`]). Reusa la normalización de la memoria ([`normalize_terms`]) para
/// indexar y buscar con el mismo criterio.
fn tokens(text: &str) -> Vec<String> {
    normalize_terms(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty() && !STOPWORDS.contains(t))
        .map(ToOwned::to_owned)
        .collect()
}

/// El índice de un documento ya tokenizado: su frecuencia por término y su largo.
struct DocIndex {
    doc: HelpDoc,
    /// Cuántas veces aparece cada término en el documento.
    freqs: HashMap<String, u32>,
    /// La cantidad de términos (con repetición): el largo del documento.
    len: u32,
}

/// El corpus de ayuda indexado: los documentos, su frecuencia de documento por
/// término (`df`) y el largo promedio, para puntuar con BM25. De sólo lectura una
/// vez armado.
pub struct HelpCorpus {
    docs: Vec<DocIndex>,
    /// En cuántos documentos aparece cada término.
    doc_freq: HashMap<String, u32>,
    /// El largo promedio de documento (en términos).
    avgdl: f64,
}

impl HelpCorpus {
    /// Arma el índice a partir de documentos ya cargados. Los documentos con cuerpo
    /// vacío (sin ningún término) se descartan: no aportan nada a la búsqueda.
    pub fn from_docs(docs: Vec<HelpDoc>) -> Self {
        let mut indexed = Vec::new();
        let mut doc_freq: HashMap<String, u32> = HashMap::new();
        let mut total_len: u64 = 0;
        for doc in docs {
            // Se indexa por título + cuerpo: el título suele traer el «cómo» de la
            // pregunta («Conectar una cuenta de Google»).
            let mut freqs: HashMap<String, u32> = HashMap::new();
            for term in tokens(&doc.title).into_iter().chain(tokens(&doc.body)) {
                *freqs.entry(term).or_insert(0) += 1;
            }
            if freqs.is_empty() {
                continue;
            }
            let len: u32 = freqs.values().sum();
            total_len += u64::from(len);
            for term in freqs.keys() {
                *doc_freq.entry(term.clone()).or_insert(0) += 1;
            }
            indexed.push(DocIndex { doc, freqs, len });
        }
        let avgdl = if indexed.is_empty() {
            0.0
        } else {
            total_len as f64 / indexed.len() as f64
        };
        Self {
            docs: indexed,
            doc_freq,
            avgdl,
        }
    }

    /// Carga el corpus de una carpeta de sólo lectura: cada `*.md` es un documento,
    /// con un front matter opcional (`---` … `---`) que da `title:` y `source:`. Sin
    /// `source`, se cita la ruta relativa a la carpeta; sin `title`, el primer
    /// encabezado `#` o el nombre del archivo. **No recorre el home**: sólo la
    /// carpeta del corpus que instala el paquete. Los documentos se ordenan por ruta
    /// para que el índice sea determinístico.
    pub fn from_dir(root: &Path) -> std::io::Result<Self> {
        let mut files = Vec::new();
        collect_markdown(root, &mut files)?;
        files.sort();
        let mut docs = Vec::new();
        for path in files {
            let raw = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                // Un archivo ilegible (binario mal nombrado, permisos) no tumba el
                // corpus: se saltea y el resto se indexa igual.
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "corpus de ayuda: archivo ilegible, se saltea");
                    continue;
                }
            };
            let relative = path.strip_prefix(root).unwrap_or(&path);
            docs.push(parse_doc(&raw, relative));
        }
        Ok(Self::from_docs(docs))
    }

    /// Arma el corpus con el **seed embebido** en el binario (el extracto how-to que
    /// genera `generar-corpus-ayuda` y versiona el repo; ver `build.rs`). Es la
    /// reserva para que la capacidad `help` esté disponible aunque el paquete no haya
    /// instalado todavía un corpus en `/usr/share/vasak-assistant/help`. Cada entrada
    /// trae su `source` (la URL pública) en el front matter, así la cita es correcta.
    pub fn from_embedded_seed() -> Self {
        let docs = seed::SEED_FILES
            .iter()
            .map(|(name, raw)| parse_doc(raw, Path::new(name)))
            .collect();
        Self::from_docs(docs)
    }

    /// Si el corpus no tiene ningún documento indexado.
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Cuántos documentos tiene el corpus.
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// Busca los `limit` pasajes más relevantes para `query` por BM25. Devuelve sólo
    /// los documentos con puntaje positivo (al menos un término de la consulta
    /// aparece): si ninguno matchea, la lista viene vacía y el que llama lo dice en
    /// vez de inventar. Ordena por puntaje descendente; a igualdad, por título, para
    /// que el orden sea estable.
    pub fn search(&self, query: &str, limit: usize) -> Vec<HelpHit> {
        // Términos distintos: un término repetido en la consulta («logs logs logs»)
        // no debe sumar su aporte BM25 más de una vez.
        let mut terms = tokens(query);
        terms.sort();
        terms.dedup();
        if terms.is_empty() || self.docs.is_empty() {
            return Vec::new();
        }
        let n = self.docs.len() as f64;
        let mut hits: Vec<HelpHit> = self
            .docs
            .iter()
            .filter_map(|entry| {
                let mut score = 0.0;
                for term in &terms {
                    let f = match entry.freqs.get(term) {
                        Some(&f) if f > 0 => f64::from(f),
                        _ => continue,
                    };
                    let df = f64::from(*self.doc_freq.get(term).unwrap_or(&0));
                    // idf BM25 con el `+1` que lo mantiene positivo aun cuando un
                    // término está en más de la mitad de los documentos.
                    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                    let norm =
                        f + BM25_K1 * (1.0 - BM25_B + BM25_B * f64::from(entry.len) / self.avgdl);
                    score += idf * (f * (BM25_K1 + 1.0)) / norm;
                }
                if score <= 0.0 {
                    return None;
                }
                Some(HelpHit {
                    title: entry.doc.title.clone(),
                    source: entry.doc.source.clone(),
                    snippet: snippet_for(&entry.doc.body, &terms),
                    score,
                })
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.title.cmp(&b.title))
        });
        // Colapsa las variantes de idioma de la misma página (la española y la
        // inglesa comparten los términos técnicos y matchearían las dos): como está
        // ordenado por puntaje, se queda la de mejor puntaje y el `limit` no se gasta
        // en dos copias del mismo documento.
        let mut seen = HashSet::new();
        hits.retain(|hit| seen.insert(canonical_source(&hit.source)));
        hits.truncate(limit);
        hits
    }
}

/// La «página canónica» de una fuente, para colapsar la versión en español y la
/// inglesa del mismo documento. Sigue el esquema del sitio: el inglés va bajo `/en/`
/// y el español en la raíz, así que se saca ese segmento de idioma de la URL; también
/// un sufijo de idioma del nombre (`.en`, `.es`) para las citas por ruta de archivo.
/// Es una heurística afinada a ese esquema: un corpus con otra convención de idioma
/// no colapsa, pero tampoco pierde resultados.
fn canonical_source(source: &str) -> String {
    let lower = source.trim_end_matches('/').to_lowercase();
    let without_lang = lower.replace("/en/", "/");
    without_lang
        .strip_suffix(".en")
        .or_else(|| without_lang.strip_suffix(".es"))
        .unwrap_or(&without_lang)
        .to_owned()
}

/// Junta recursivamente las rutas de los `*.md` bajo `root`. Una carpeta que no
/// existe no es un error: devuelve una lista vacía (corpus no instalado).
fn collect_markdown(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(dir = %dir.display(), %error, "corpus de ayuda: entrada ilegible, se saltea");
                continue;
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "corpus de ayuda: tipo ilegible, se saltea");
                continue;
            }
        };
        if file_type.is_dir() {
            // Una subcarpeta ilegible no tumba el corpus: se saltea con un aviso y el
            // resto se indexa igual (la raíz ilegible sí propaga, para caer al seed).
            if let Err(error) = collect_markdown(&path, out) {
                tracing::warn!(dir = %path.display(), %error, "corpus de ayuda: subcarpeta ilegible, se saltea");
            }
        } else if file_type.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

/// Parte un archivo del corpus en un [`HelpDoc`]: lee el front matter opcional
/// (`title:`, `source:`) y toma el resto como cuerpo. Los valores que faltan caen a
/// la ruta relativa (fuente) y al primer encabezado `#` o el nombre del archivo
/// (título).
fn parse_doc(raw: &str, relative: &Path) -> HelpDoc {
    let (front, body) = split_front_matter(raw);
    let mut title = None;
    let mut source = None;
    for line in front.lines() {
        if let Some(value) = line.strip_prefix("title:") {
            title = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("source:") {
            source = Some(value.trim().to_owned());
        }
    }
    let path_citation = relative.to_string_lossy().into_owned();
    let title = title.filter(|t| !t.is_empty()).unwrap_or_else(|| {
        first_heading(body).unwrap_or_else(|| {
            relative
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path_citation.clone())
        })
    });
    let source = source.filter(|s| !s.is_empty()).unwrap_or(path_citation);
    HelpDoc {
        title,
        source,
        body: body.trim().to_owned(),
    }
}

/// Separa el front matter (`---` … `---` al inicio) del cuerpo. Sin front matter,
/// el front es vacío y el cuerpo es todo el texto.
fn split_front_matter(raw: &str) -> (&str, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return ("", trimmed);
    };
    // El cierre es una línea que es exactamente `---`.
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if bare == "---" {
            let front = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return (front, body);
        }
        offset += line.len();
    }
    // Front matter sin cierre: se trata todo como cuerpo, para no perder el texto.
    ("", trimmed)
}

/// El primer encabezado Markdown (`# …`) del cuerpo, si hay.
fn first_heading(body: &str) -> Option<String> {
    body.lines().find_map(|line| {
        line.strip_prefix('#')
            .map(|h| h.trim_start_matches('#').trim().to_owned())
            .filter(|h| !h.is_empty())
    })
}

/// Arma el extracto de un documento para una consulta, **conservando el texto que
/// matchea**. Elige la línea no vacía con más términos de la consulta (a igualdad, la
/// primera); si ninguna matchea, la primera con texto. Entonces:
/// - si la línea elegida es un encabezado, suma la prosa que le sigue (las
///   instrucciones): un título solo no ayuda y la herramienta no ofrece leer el
///   documento entero;
/// - si es prosa que excede el tope, centra la ventana en el primer término que
///   matchea, para que el fragmento relevante no quede fuera del recorte.
///
/// El texto del resultado se acota a [`SNIPPET_CHARS`] caracteres (los `…` de borde
/// pueden sumar un par más), en un límite de carácter.
fn snippet_for(body: &str, terms: &[String]) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut best: Option<(usize, usize)> = None; // (términos que matchean, índice)
    let mut first_nonempty: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if first_nonempty.is_none() {
            first_nonempty = Some(idx);
        }
        let line_terms = tokens(line);
        let matches = terms.iter().filter(|t| line_terms.contains(t)).count();
        if matches == 0 {
            continue;
        }
        let better = match best {
            Some((best_matches, _)) => matches > best_matches,
            None => true,
        };
        if better {
            best = Some((matches, idx));
            if matches == terms.len() {
                break;
            }
        }
    }
    let Some(chosen_idx) = best.map(|(_, idx)| idx).or(first_nonempty) else {
        return String::new();
    };
    let chosen = lines[chosen_idx].trim();
    if is_heading(chosen) {
        heading_excerpt(&lines, chosen_idx)
    } else {
        prose_excerpt(chosen, terms)
    }
}

/// Si la línea (ya recortada) es un encabezado Markdown (`#`).
fn is_heading(line: &str) -> bool {
    line.starts_with('#')
}

/// Un extracto que arranca en el encabezado `idx` y le suma la prosa que sigue (hasta
/// el próximo encabezado o hasta llenar el tope), para que las instrucciones no se
/// pierdan cuando lo que matchea es el título.
fn heading_excerpt(lines: &[&str], idx: usize) -> String {
    let heading = lines[idx].trim().trim_start_matches('#').trim();
    let mut parts: Vec<&str> = Vec::new();
    let mut taken = 0usize;
    if !heading.is_empty() {
        parts.push(heading);
        taken += heading.chars().count();
    }
    for line in &lines[idx + 1..] {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_heading(trimmed) {
            break;
        }
        parts.push(trimmed);
        taken += trimmed.chars().count() + 1;
        if taken >= SNIPPET_CHARS {
            break;
        }
    }
    truncate_chars(&parts.join(" "), SNIPPET_CHARS)
}

/// Un extracto de una línea de prosa: si entra en el tope, tal cual; si no, una
/// ventana de [`SNIPPET_CHARS`] caracteres centrada en el primer término que matchea,
/// así el texto relevante queda dentro del recorte aunque esté lejos del comienzo.
fn prose_excerpt(line: &str, terms: &[String]) -> String {
    if line.chars().count() <= SNIPPET_CHARS {
        return line.to_owned();
    }
    let match_at = match_char_offset(line, terms).unwrap_or(0);
    window_around(line, match_at, SNIPPET_CHARS)
}

/// La posición (en caracteres) de la primera palabra de `line` cuyo término
/// normalizado está en `terms`. `None` si ninguna palabra matchea.
fn match_char_offset(line: &str, terms: &[String]) -> Option<usize> {
    let mut word = String::new();
    let mut word_start = 0usize;
    for (char_idx, ch) in line.chars().enumerate() {
        if ch.is_alphanumeric() {
            if word.is_empty() {
                word_start = char_idx;
            }
            word.push(ch);
        } else {
            if !word.is_empty() && word_matches(&word, terms) {
                return Some(word_start);
            }
            word.clear();
        }
    }
    if !word.is_empty() && word_matches(&word, terms) {
        return Some(word_start);
    }
    None
}

/// Si la palabra, normalizada como al indexar, coincide con algún término.
fn word_matches(word: &str, terms: &[String]) -> bool {
    tokens(word).iter().any(|t| terms.contains(t))
}

/// Una ventana de `max` caracteres de contenido alrededor de `match_at`, con `…` en
/// los bordes recortados (que pueden sumar un par de caracteres al total). Deja un
/// cuarto del ancho de contexto antes del match y el resto después. Corta en límites
/// de carácter.
fn window_around(line: &str, match_at: usize, max: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    let total = chars.len();
    if total <= max {
        return line.to_owned();
    }
    let lead = max / 4;
    let mut start = match_at.saturating_sub(lead);
    if start + max > total {
        start = total - max;
    }
    let end = (start + max).min(total);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end].iter());
    if end < total {
        out.push('…');
    }
    out
}

/// Recorta `text` a lo sumo a `max` caracteres, agregando `…` si se cortó. Corta en
/// un límite de carácter (no de byte), así nunca parte un carácter multibyte.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

/// La habilidad de ayuda. Guarda el corpus indexado (compartido, de sólo lectura).
pub struct HelpSkill {
    corpus: Arc<HelpCorpus>,
}

impl HelpSkill {
    pub fn new(corpus: Arc<HelpCorpus>) -> Self {
        Self { corpus }
    }

    fn search(&self, args: &serde_json::Value) -> Result<ToolOutcome, Error> {
        let query = string_arg(args, "query")?;
        let limit = args
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map(|n| (n as usize).clamp(1, MAX_LIMIT))
            .unwrap_or(DEFAULT_LIMIT);
        let hits = self.corpus.search(&query, limit);
        let results: Vec<_> = hits
            .into_iter()
            .map(|hit| {
                json!({
                    "title": hit.title,
                    "source": hit.source,
                    "snippet": hit.snippet,
                })
            })
            .collect();
        Ok(ToolOutcome::Result(
            json!({ "results": results }).to_string(),
        ))
    }
}

impl Skill for HelpSkill {
    fn domain(&self) -> &'static str {
        DOMAIN_HELP
    }

    /// Sin recurso de permiso: la ayuda no toca datos de la persona ni sale a la
    /// red, así que no hay nada que consentir. El servicio se saltea la comprobación
    /// cuando el permiso es vacío.
    fn permission(&self) -> &'static str {
        ""
    }

    /// La ayuda es documentación pública: su contenido se enmarca como dato no
    /// confiable (el corpus podría traer marcas de inyección), pero no es
    /// privado, así que el intercambio del turno —la pregunta y la respuesta—
    /// se conserva en el historial para los seguimientos.
    fn private(&self) -> bool {
        false
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![tool(
            "search_help",
            "Busca en la documentación local de VasakOS cómo hacer algo (configurar, usar una \
             aplicación, resolver un problema del escritorio). Sólo lectura, de un corpus que se \
             instala con el sistema. Devuelve pasajes con su `source` (una URL o una ruta): \
             respondé a partir de ellos y **citá la fuente**. Si `results` viene vacío, decile \
             a la persona que la documentación local no cubre eso, sin inventar.",
            json!({
                "query": {"type": "string", "description": "Qué quiere hacer o saber la persona, en sus palabras."},
                "limit": {"type": "integer", "description": "Cuántos pasajes traer como mucho (1 a 5). Por omisión 3."}
            }),
            &["query"],
        )]
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: &'a serde_json::Value,
        _ctx: &'a SkillCtx,
    ) -> BoxFuture<'a, Result<ToolOutcome, Error>> {
        Box::pin(async move {
            match name {
                "search_help" => self.search(args),
                other => Err(Error::InvalidArgs(format!(
                    "la ayuda no tiene una herramienta «{other}»"
                ))),
            }
        })
    }

    fn probe(&self) -> BoxFuture<'_, bool> {
        // En pie si el corpus tiene al menos un documento indexado. Sin corpus, la
        // capacidad se ve no disponible, nunca rota.
        let alive = !self.corpus.is_empty();
        Box::pin(async move { alive })
    }
}

#[cfg(test)]
#[path = "help_tests.rs"]
mod tests;
