//! La habilidad de logs: que Lince lea el registro del sistema (journald) para
//! ayudar a diagnosticar un problema.
//!
//! No usa `libsystemd`: corre **`journalctl` como proceso hijo** y parsea su
//! salida `-o json` línea por línea, con el mismo patrón ya auditado del token
//! del broker (`broker/src/token.rs`): `env_clear`, `PATH`
//! acotado, binario por **ruta absoluta** (`/usr/bin/journalctl`, nunca por
//! PATH), un plazo corto, `kill_on_drop`, y **nunca** se registra el stdout ni el
//! stderr del hijo (sólo el código de salida, por categoría). Así una app
//! confinada no puede plantar un `journalctl` propio antes en el PATH ni
//! envenenar el entorno.
//!
//! Hay **dos alcances**: el journal del usuario (`--user`, por omisión) y el del
//! sistema (`--system`). El de sistema puede traer datos de otras sesiones y
//! servicios, así que además del consentimiento (el recurso `logs`) pide que la
//! persona lo habilite en el panel (`logs_allow_system`). El acceso real al
//! journal de sistema lo da la pertenencia de la cuenta al grupo
//! `systemd-journal`; sin ella, `journalctl --system` no devuelve nada y la
//! capacidad se ve **no disponible, nunca rota** (decisión 2 del taller).
//!
//! Como `files` y `web`, el permiso `logs` es **consentimiento y visibilidad, no
//! una frontera**. Lo que de verdad acota qué se lee son los topes duros de abajo
//! (cuántas líneas, cuánto hacia atrás, cuántos bytes) y la validación estricta
//! de cada argumento antes de pasárselo a `journalctl`: nada que mande el modelo
//! viaja crudo a la línea de comandos.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};
use tokio::process::Command;

use super::{Skill, SkillCtx, ToolOutcome, PERMISSION_LOGS};
use crate::backend::{BoxFuture, ToolDef};
use crate::memory::filter::redact_secrets;
use vasak_assistant_protocol::{Error, DOMAIN_LOGS};

/// La ruta absoluta de `journalctl` en producción. Absoluta a propósito: no se
/// resuelve por PATH, que una app confinada podría torcer (igual que `ant` en el
/// broker).
const JOURNALCTL_BIN: &str = "/usr/bin/journalctl";

/// El `PATH` acotado con el que corre `journalctl`: sólo las rutas del sistema.
/// No se hereda el de la sesión (podría venir envenenado).
const SAFE_PATH: &str = "/usr/bin:/bin";

/// La variable que, **sólo en pruebas**, pisa el binario `journalctl` (un
/// `journalctl` de mentira que `qa` inyecta). En release ni se lee. El camino
/// principal de prueba es inyectar un [`JournalReader`] falso; esto es el
/// respaldo para probar el lector real.
#[cfg(test)]
const JOURNALCTL_BIN_ENV: &str = "VASAK_JOURNALCTL_BIN";

/// Cuántas líneas trae una consulta por omisión.
const DEFAULT_LINES: usize = 100;

/// El tope duro de líneas: el `lines` pedido se recorta a esto.
const MAX_LINES: usize = 500;

/// El `since` relativo por omisión: la última hora.
const DEFAULT_SINCE: &str = "-1h";

/// El tope del `since` relativo, por unidad: no se mira más de 7 días hacia
/// atrás, dicho como días, horas o minutos.
const MAX_LOOKBACK_DAYS: u64 = 7;
const MAX_LOOKBACK_HOURS: u64 = MAX_LOOKBACK_DAYS * 24;
const MAX_LOOKBACK_MINUTES: u64 = MAX_LOOKBACK_HOURS * 60;

/// El tope de bytes de la salida **ensamblada** (las líneas compactas que se
/// devuelven). Al pasarlo se corta y se marca `truncated`. Acota el tamaño de la
/// respuesta que le llega al modelo, pase lo que pase.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Cuánto se espera a que `journalctl` responda antes de darlo por no disponible.
/// Corto: lee archivos locales del journal.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Una unidad de systemd válida: letras, dígitos, `@ . _ - : \`, y que **no
/// empiece con `-`** (el primer carácter no es `-`, así no se confunde con una
/// bandera). Se aceptan `:` y `\` en la cola para no rechazar nombres legítimos
/// como los escapes de systemd (`dev-disk-by\x2duuid-….device`) o `foo:bar`; el
/// argv se arma sin shell, así que no hay riesgo de inyección por esos caracteres.
static UNIT_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9@._][A-Za-z0-9@._:\\-]*$").expect("patrón válido"));

/// Un `since` relativo: `-Nm`, `-Nh` o `-Nd`. Es la **única** forma aceptada: no
/// hay forma absoluta (ISO) a propósito, porque una fecha lejana saltearía el
/// tope duro [`MAX_LOOKBACK_DAYS`] (un tope de seguridad/DoS) y abriría todo el
/// journal. Con sólo la forma relativa, el tope se hace valer sin sumar un crate
/// de fechas.
static RELATIVE_SINCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-(\d+)([mhd])$").expect("patrón válido"));

/// Qué journal se mira.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogScope {
    /// El journal de la sesión de la persona (`--user`).
    User,
    /// El journal del sistema (`--system`): pide `logs_allow_system`.
    System,
}

/// Una consulta ya validada al journal: lo que [`JournalReader`] recibe. Todos
/// los campos vienen saneados por [`LogsSkill`] antes de llegar acá.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogQuery {
    pub scope: LogScope,
    /// La unidad a filtrar (`-u`), ya validada; `None` para no filtrar.
    pub unit: Option<String>,
    /// La prioridad máxima (`--priority`), ya recortada a 0..=7; `None` para no
    /// filtrar.
    pub priority: Option<u8>,
    /// El `--since`, ya validado (relativo acotado o ISO).
    pub since: String,
    /// Cuántas líneas (`-n`), ya recortadas al tope.
    pub lines: usize,
}

/// Por qué no se pudo leer el journal.
#[derive(Debug)]
pub enum JournalError {
    /// No disponible: el binario no está, no hay permiso (journal de sistema sin
    /// acceso), o `journalctl` salió con error. Se trata como «no disponible».
    Unavailable,
    /// Falló de otra forma (tardó de más): el motivo, para el modelo.
    Failed(String),
}

/// De dónde salen las líneas del journal. Rasgo angosto para que las pruebas
/// pongan uno de mentira sin spawnear nada (el camino principal de prueba).
pub trait JournalReader: Send + Sync {
    /// Devuelve el stdout crudo de `journalctl -o json` para la consulta, o un
    /// error clasificado.
    fn read<'a>(&'a self, query: &'a LogQuery) -> BoxFuture<'a, Result<String, JournalError>>;
}

/// El lector real: spawnea `journalctl` con el patrón endurecido del token del
/// broker.
pub struct JournalctlReader;

impl JournalctlReader {
    pub fn new() -> Self {
        Self
    }
}

impl Default for JournalctlReader {
    fn default() -> Self {
        Self::new()
    }
}

impl JournalReader for JournalctlReader {
    fn read<'a>(&'a self, query: &'a LogQuery) -> BoxFuture<'a, Result<String, JournalError>> {
        Box::pin(async move { run_journalctl(query).await })
    }
}

/// El binario `journalctl` a correr: la ruta absoluta de producción. Sólo en
/// pruebas `VASAK_JOURNALCTL_BIN` la pisa para inyectar uno de mentira.
fn journalctl_bin() -> std::ffi::OsString {
    #[cfg(test)]
    if let Some(bin) = std::env::var_os(JOURNALCTL_BIN_ENV).filter(|value| !value.is_empty()) {
        return bin;
    }
    JOURNALCTL_BIN.into()
}

/// Corre `journalctl` con el entorno vaciado y sólo un PATH acotado, y devuelve
/// su stdout. Nunca registra stdout ni stderr (podrían traer datos): sólo el
/// código de salida, por categoría. Un fallo de spawn o una salida no-cero son
/// [`JournalError::Unavailable`]; el timeout, [`JournalError::Failed`].
async fn run_journalctl(query: &LogQuery) -> Result<String, JournalError> {
    let mut command = Command::new(journalctl_bin());
    command.arg(match query.scope {
        LogScope::User => "--user",
        // Explícito: nunca el default de `journalctl`, que mezcla usuario y sistema.
        LogScope::System => "--system",
    });
    command.args(["-o", "json"]);
    // Se pide una línea de más que el tope: si `journalctl` devuelve `lines + 1`,
    // [`parse_entries`] sabe que hubo recorte por cantidad, descarta la más vieja
    // de más y marca `truncated`. `query.lines` ya viene recortado a `MAX_LINES`,
    // así que `+ 1` llega a lo sumo a 501.
    command.arg("-n").arg((query.lines + 1).to_string());
    // Pegado en un solo argumento, con el valor ya validado.
    command.arg(format!("--since={}", query.since));
    if let Some(priority) = query.priority {
        command.arg(format!("--priority={priority}"));
    }
    if let Some(unit) = &query.unit {
        command.arg("-u").arg(unit);
    }
    command
        .env_clear()
        .env("PATH", SAFE_PATH)
        // Al vencer el plazo el future se dropea; sin esto el hijo quedaría vivo.
        .kill_on_drop(true);
    match tokio::time::timeout(SPAWN_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(Ok(output)) => {
            // Sólo el código de salida, nunca stdout/stderr: podrían traer datos.
            tracing::warn!(code = output.status.code(), "journalctl salió con error");
            Err(JournalError::Unavailable)
        }
        Ok(Err(_)) => {
            tracing::warn!("no se pudo ejecutar journalctl (¿está instalado?)");
            Err(JournalError::Unavailable)
        }
        Err(_) => {
            tracing::warn!("journalctl no respondió a tiempo");
            Err(JournalError::Failed(
                "el journal no respondió a tiempo".into(),
            ))
        }
    }
}

/// La habilidad de logs. Guarda el lector (real o de prueba), si el journal de
/// sistema está habilitado y la lista opcional de unidades permitidas.
pub struct LogsSkill {
    reader: Arc<dyn JournalReader>,
    logs_allow_system: bool,
    logs_allowed_units: Vec<String>,
}

impl LogsSkill {
    pub fn new(
        reader: Arc<dyn JournalReader>,
        logs_allow_system: bool,
        logs_allowed_units: Vec<String>,
    ) -> Self {
        Self {
            reader,
            logs_allow_system,
            logs_allowed_units,
        }
    }

    /// Arma la consulta validada desde los argumentos del modelo. Nada crudo
    /// llega a `journalctl`: cada campo se valida o se recorta, y lo que no cuadra
    /// da `InvalidArgs` para que el modelo lo corrija.
    fn build_query(&self, args: &Value) -> Result<LogQuery, Error> {
        let scope = parse_scope(args)?;
        let unit = parse_unit(args, &self.logs_allowed_units)?;
        let priority = parse_priority(args)?;
        let since = parse_since(args)?;
        let lines = parse_lines(args)?;
        Ok(LogQuery {
            scope,
            unit,
            priority,
            since,
            lines,
        })
    }

    async fn read_logs(&self, args: &Value) -> Result<ToolOutcome, Error> {
        let query = self.build_query(args)?;
        // Gate del journal de sistema: sin habilitar, ni se spawnea. El texto
        // permite distinguir «no concedido» de «no disponible».
        if query.scope == LogScope::System && !self.logs_allow_system {
            return Err(Error::Backend(
                "Los logs de sistema no están habilitados; la persona puede activarlos en la configuración."
                    .into(),
            ));
        }
        let raw = match self.reader.read(&query).await {
            Ok(raw) => raw,
            Err(JournalError::Unavailable) => {
                return Err(Error::Backend(unavailable_text(query.scope)))
            }
            Err(JournalError::Failed(reason)) => {
                return Err(Error::Backend(format!(
                    "No se pudieron leer los logs: {reason}"
                )))
            }
        };
        // Degradación del journal de sistema: concedido pero sin líneas (sin
        // acceso real, p. ej. la cuenta no está en `systemd-journal`) se ve «no
        // disponible, nunca roto». En el journal de usuario, una salida vacía es
        // legítima (0 entradas, no un error).
        if query.scope == LogScope::System && raw.lines().all(|line| line.trim().is_empty()) {
            return Err(Error::Backend(unavailable_text(LogScope::System)));
        }
        let (entries, truncated) = parse_entries(&raw, query.lines);
        let json = json!({ "entries": entries, "truncated": truncated }).to_string();
        Ok(ToolOutcome::Result(json))
    }
}

/// El texto de «no disponible», distinto según el alcance y **distinto del de
/// «no concedido»** del gate de sistema.
fn unavailable_text(scope: LogScope) -> String {
    match scope {
        LogScope::System => "Los logs de sistema no están disponibles para esta cuenta.".into(),
        LogScope::User => "Los logs no están disponibles (¿journalctl está instalado?).".into(),
    }
}

/// Si los argumentos piden el journal de **sistema**, con la **misma**
/// normalización que [`parse_scope`] (sólo `trim`): así `service` arma el detalle
/// del diálogo de permiso sin duplicar —ni desincronizar— esa normalización. Un
/// `scope` ausente, inválido o distinto de «system» no cuenta como sistema.
pub(crate) fn scope_is_system(args: &Value) -> bool {
    matches!(parse_scope(args), Ok(LogScope::System))
}

/// `scope`: `"user"` (por omisión) o `"system"`. Cualquier otra cosa, o un valor
/// que no es texto, es `InvalidArgs`.
fn parse_scope(args: &Value) -> Result<LogScope, Error> {
    match args.get("scope") {
        None | Some(Value::Null) => Ok(LogScope::User),
        Some(Value::String(value)) => match value.trim() {
            "user" => Ok(LogScope::User),
            "system" => Ok(LogScope::System),
            _ => Err(Error::InvalidArgs(
                "«scope» tiene que ser «user» o «system».".into(),
            )),
        },
        Some(_) => Err(Error::InvalidArgs("«scope» no es texto.".into())),
    }
}

/// `unit`: opcional. Si está, tiene que pasar el charset ([`UNIT_PATTERN`]) y, si
/// hay una lista de unidades permitidas, pertenecer a ella. Un valor que no es
/// texto es `InvalidArgs`.
///
/// Cuando hay una lista de unidades permitidas (`logs_allowed_units` no vacía), la
/// unidad es **obligatoria**: sin ella, `journalctl` traería el journal entero,
/// salteando el recorte. Por eso, lista no vacía y `unit` ausente o vacía →
/// `InvalidArgs`. Con la lista vacía (sin recorte), `unit` sigue siendo opcional.
fn parse_unit(args: &Value, allowed: &[String]) -> Result<Option<String>, Error> {
    let raw = match args.get("unit") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => return Err(Error::InvalidArgs("«unit» no es texto.".into())),
    };
    let Some(unit) = raw else {
        if !allowed.is_empty() {
            return Err(Error::InvalidArgs(
                "hay que especificar una de las unidades que se pueden consultar.".into(),
            ));
        }
        return Ok(None);
    };
    if !UNIT_PATTERN.is_match(&unit) {
        return Err(Error::InvalidArgs(
            "«unit» no es un nombre de unidad válido.".into(),
        ));
    }
    if !allowed.is_empty() && !allowed.iter().any(|u| u == &unit) {
        return Err(Error::InvalidArgs(
            "esa unidad no está entre las que se pueden consultar.".into(),
        ));
    }
    Ok(Some(unit))
}

/// Un argumento numérico como entero, tolerando que el modelo mande un flotante
/// entero (`50.0`): se redondea. `None` si no es número.
fn as_int(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f.round() as i64))
}

/// `priority`: opcional, recortada a 0..=7. Un valor que no es número es
/// `InvalidArgs`.
fn parse_priority(args: &Value) -> Result<Option<u8>, Error> {
    match args.get("priority") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let number = as_int(value)
                .ok_or_else(|| Error::InvalidArgs("«priority» no es un número.".into()))?;
            Ok(Some(number.clamp(0, 7) as u8))
        }
    }
}

/// `since`: opcional, por omisión [`DEFAULT_SINCE`]. **Sólo** una forma relativa
/// acotada (`-Nm`/`-Nh`/`-Nd`, dentro de [`MAX_LOOKBACK_DAYS`]); cualquier otra
/// cosa es `InvalidArgs`. No se acepta una fecha absoluta (ISO): saltearía el tope
/// duro de cuánto se mira hacia atrás (ver [`RELATIVE_SINCE`]).
fn parse_since(args: &Value) -> Result<String, Error> {
    let raw = match args.get("since") {
        None | Some(Value::Null) => return Ok(DEFAULT_SINCE.into()),
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(_) => return Err(Error::InvalidArgs("«since» no es texto.".into())),
    };
    if raw.is_empty() {
        return Ok(DEFAULT_SINCE.into());
    }
    let invalid = || {
        Error::InvalidArgs(
            "«since» no es válido: usá una forma relativa como «-1h», «-30m» o «-2d» (hasta 7 días)."
                .into(),
        )
    };
    let Some(caps) = RELATIVE_SINCE.captures(&raw) else {
        return Err(invalid());
    };
    let amount: u64 = caps[1].parse().map_err(|_| invalid())?;
    let max = match &caps[2] {
        "m" => MAX_LOOKBACK_MINUTES,
        "h" => MAX_LOOKBACK_HOURS,
        "d" => MAX_LOOKBACK_DAYS,
        _ => return Err(invalid()),
    };
    if amount > max {
        return Err(Error::InvalidArgs(format!(
            "«since» mira demasiado atrás: el tope es {MAX_LOOKBACK_DAYS} días."
        )));
    }
    Ok(raw)
}

/// `lines`: opcional, por omisión [`DEFAULT_LINES`], recortada a 1..=[`MAX_LINES`].
/// Un valor que no es número es `InvalidArgs`.
fn parse_lines(args: &Value) -> Result<usize, Error> {
    match args.get("lines") {
        None | Some(Value::Null) => Ok(DEFAULT_LINES),
        Some(value) => {
            let number = as_int(value)
                .ok_or_else(|| Error::InvalidArgs("«lines» no es un número.".into()))?;
            Ok(number.clamp(1, MAX_LINES as i64) as usize)
        }
    }
}

/// Parsea el stdout `-o json` línea por línea y arma las entradas curadas. Cada
/// línea se parsea con `serde_json`; una que no parsea se ignora (resistente a
/// inyección de delimitadores falsos).
///
/// `journalctl -n` devuelve las **últimas** entradas, en orden cronológico (la
/// más nueva al final). Los dos recortes —por `max_lines` y por
/// [`MAX_OUTPUT_BYTES`]— **conservan las más nuevas** (las que importan para
/// diagnosticar), descartando desde el principio, y se devuelven en orden
/// cronológico. Al recortar se marca `truncated`.
fn parse_entries(raw: &str, max_lines: usize) -> (Vec<Value>, bool) {
    let mut all: Vec<Value> = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|value| curated_entry(&value))
        .collect();
    let mut truncated = false;
    // Recorte por líneas: el lector real pide `max_lines + 1` (ver
    // `run_journalctl`), así que recibir más de `max_lines` significa que había
    // más. Se queda con las últimas `max_lines` (las más nuevas) y marca el corte.
    if all.len() > max_lines {
        all = all.split_off(all.len() - max_lines);
        truncated = true;
    }
    // Recorte por bytes: se cuentan desde el final (las más nuevas) y se queda con
    // las que entran en el tope, sin perder las recientes.
    let mut bytes = 0usize;
    let mut kept = 0usize;
    for entry in all.iter().rev() {
        let size = serde_json::to_string(entry).map(|s| s.len()).unwrap_or(0);
        if bytes + size > MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        bytes += size;
        kept += 1;
    }
    let entries = all.split_off(all.len() - kept);
    (entries, truncated)
}

/// Extrae de una entrada del journal sólo los campos curados: `time`
/// (`__REALTIME_TIMESTAMP`), `priority` (`PRIORITY`), `unit` (`_SYSTEMD_UNIT`; si
/// falta, `_SYSTEMD_USER_UNIT` —el journal de usuario usa este—; y si falta,
/// `SYSLOG_IDENTIFIER`) y `message` (`MESSAGE`). Al `message` —el único campo de
/// contenido libre— se le aplica [`redact_secrets`]; a `time`/`unit` no.
fn curated_entry(value: &Value) -> Value {
    let time = field_str(value.get("__REALTIME_TIMESTAMP")).unwrap_or_default();
    let priority = field_str(value.get("PRIORITY")).unwrap_or_default();
    let unit = field_str(value.get("_SYSTEMD_UNIT"))
        .or_else(|| field_str(value.get("_SYSTEMD_USER_UNIT")))
        .or_else(|| field_str(value.get("SYSLOG_IDENTIFIER")))
        .unwrap_or_default();
    let message = message_text(value.get("MESSAGE"));
    json!({
        "time": time,
        "priority": priority,
        "unit": unit,
        "message": redact_secrets(&message),
    })
}

/// Un campo del journal como texto, o `None` si falta o no es una cadena. En
/// `-o json`, los campos no-UTF8 llegan como arreglo de bytes; acá sólo se toma
/// la forma de cadena, que es la de estos campos.
fn field_str(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

/// El marcador para un `MESSAGE` que `journalctl` **omite por tamaño**: en
/// `-o json` lo emite como `null`. Se deja esta marca en vez de una cadena vacía,
/// para no perder en silencio que ahí había un mensaje (grande).
const MESSAGE_OMITTED: &str = "«mensaje omitido por tamaño»";

/// El `MESSAGE` como texto. En `-o json`, `journalctl` lo emite de varias formas:
/// - cadena, cuando es UTF-8;
/// - **arreglo de enteros (bytes)**, cuando trae bytes que no son UTF-8 —muy
///   común, por ejemplo con secuencias ANSI de color—; se decodifica con
///   `String::from_utf8_lossy` (los bytes inválidos quedan como el carácter de
///   reemplazo), así esas entradas no salen vacías;
/// - **arreglo de valores**, cuando el campo viene **repetido** (varios `MESSAGE`
///   en la misma entrada); se conservan todos, uno por línea, en vez de perderlos;
/// - `null`, cuando lo **omitió por tamaño**; se marca con [`MESSAGE_OMITTED`].
///
/// Un `MESSAGE` ausente o de otra forma se representa como vacío.
fn message_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => MESSAGE_OMITTED.to_owned(),
        Some(Value::Array(items)) => {
            // Un arreglo de puros enteros son los bytes de un valor no-UTF8; si no
            // (cadenas, o a su vez arreglos de bytes), es el campo repetido.
            if !items.is_empty() && items.iter().all(serde_json::Value::is_number) {
                decode_bytes(items)
            } else {
                items
                    .iter()
                    .map(|item| message_text(Some(item)))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        _ => String::new(),
    }
}

/// Decodifica un arreglo de enteros (0..=255) como texto UTF-8, con el carácter de
/// reemplazo para los bytes inválidos.
fn decode_bytes(items: &[Value]) -> String {
    let bytes: Vec<u8> = items
        .iter()
        .filter_map(serde_json::Value::as_u64)
        .filter(|byte| *byte <= 255)
        .map(|byte| byte as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

impl Skill for LogsSkill {
    fn domain(&self) -> &'static str {
        DOMAIN_LOGS
    }

    fn permission(&self) -> &'static str {
        PERMISSION_LOGS
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef {
            name: "read_logs".into(),
            description: "Lee entradas recientes del registro del sistema (journald): la hora, la \
                          prioridad, la unidad y el mensaje. Sólo lectura. Por omisión mira los \
                          logs de la sesión de la persona («user»); «system» mira los del sistema, \
                          si están habilitados. Útil para diagnosticar un problema reciente."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "unit": {"type": "string", "description": "La unidad de systemd a filtrar (p. ej. «NetworkManager.service»). Opcional."},
                    "priority": {"type": "integer", "description": "Prioridad máxima, de 0 (emergencia) a 7 (debug). Opcional."},
                    "since": {"type": "string", "description": "Desde cuándo, sólo en forma relativa: «-1h», «-30m», «-2d» (hasta 7 días). Por omisión la última hora."},
                    "lines": {"type": "integer", "description": "Cuántas entradas traer (hasta 500). Por omisión 100."},
                    "scope": {"type": "string", "description": "«user» (por omisión) para los logs de la sesión, o «system» para los del sistema."}
                },
                "required": []
            }),
        }]
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
        _ctx: &'a SkillCtx,
    ) -> BoxFuture<'a, Result<ToolOutcome, Error>> {
        Box::pin(async move {
            match name {
                "read_logs" => self.read_logs(args).await,
                other => Err(Error::InvalidArgs(format!(
                    "los logs no tienen una herramienta «{other}»"
                ))),
            }
        })
    }

    fn probe(&self) -> BoxFuture<'_, bool> {
        // Barato y **sin spawnear**: `Capabilities` lo llama por cada consulta, y
        // los probes de `files`/`web` no hacen E/S pesada; éste tampoco. Sólo
        // comprueba que el binario de `journalctl` esté presente (una de las
        // opciones del diseño: «binario presente»). El acceso real al journal, el
        // gate del journal de sistema y la degradación «no disponible» se resuelven
        // por consulta, en `read_logs`.
        Box::pin(async move { std::path::Path::new(&journalctl_bin()).exists() })
    }
}

#[cfg(test)]
#[path = "logs_tests.rs"]
mod tests;
