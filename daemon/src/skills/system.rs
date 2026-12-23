//! La habilidad de estado del sistema: que Lince lea cómo está la máquina —uso
//! de CPU, de memoria, batería, interfaces de red y los procesos que más
//! consumen— para ayudar a diagnosticar un problema de rendimiento.
//!
//! No usa `sysinfo` ni ningún servicio: lee **directo** `/proc` y `/sys` con
//! `std::fs`, igual que el espejo de la habilidad de logs lee el journal. La
//! frontera de privacidad la pone **el código**: se enumeran los pids y se
//! descartan los que no son del propio uid del demonio (el dueño de
//! `/proc/<pid>`), *fail-closed* —si no se puede saber el dueño, el pid se
//! descarta—, así que acá nunca aparecen los procesos de otras personas. El
//! `ProtectProc=invisible` del unit es defensa en profundidad y nada más: el
//! *user manager* de systemd no lo hace cumplir sin `PrivateUsers=`, de modo que
//! no se puede confiar en él como frontera. Como `files`, `web` y `logs`, el
//! permiso `status` es consentimiento y visibilidad, no una frontera; lo que de
//! verdad acota qué sale son el filtro por uid, los topes duros de abajo y que de
//! cada proceso se expone sólo la línea de comandos **redactada y recortada**,
//! nunca `exe`, `environ`, `cwd`, el uid, las conexiones, la IP ni la MAC.
//!
//! # El %CPU
//!
//! El uso de CPU es una tasa, no un número que esté escrito en ningún archivo: se
//! mide tomando **dos muestras** de los contadores de jiffies (`/proc/stat` y
//! `/proc/<pid>/stat`) separadas por una ventana corta ([`CPU_SAMPLE_WINDOW`], 300
//! ms, el criterio «instantáneo» que eligió la persona) y mirando el delta. El
//! `%cpu` global es `(1 - Δidle/Δtotal) * 100`; el de cada proceso,
//! `Δ(utime+stime) / Δtotal * núcleos * 100`, normalizado al total de CPUs como
//! muestra `top` por omisión (un proceso que satura un núcleo da ~100 %).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::{tool, Skill, SkillCtx, ToolOutcome, PERMISSION_STATUS};
use crate::backend::{BoxFuture, ToolDef};
use crate::memory::filter::{redact_secrets, REDACTED};
use vasak_assistant_protocol::{Error, DOMAIN_STATUS};

/// Cuántos procesos trae la lista por omisión.
const DEFAULT_PROCESSES: usize = 5;

/// El tope duro de procesos: el `processes` pedido se recorta a esto.
const MAX_PROCESSES: usize = 20;

/// El tope de bytes de la línea de comandos de cada proceso: se redacta y luego se
/// recorta a esto (respetando los límites de carácter).
const MAX_CMDLINE_BYTES: usize = 256;

/// Cuántos bytes de `/proc/<pid>/cmdline` se leen como mucho, antes de redactar y
/// recortar: no se carga en memoria una línea de comandos gigante sólo para tirar
/// casi toda. Holgado frente a [`MAX_CMDLINE_BYTES`] para no cortar un secreto justo
/// antes de tacharlo.
const CMDLINE_READ_CAP: u64 = 4096;

/// Cuántas interfaces de red se informan como mucho. Acota la salida en una
/// máquina con muchas interfaces virtuales.
const MAX_NET_IFACES: usize = 16;

/// El tope de bytes del JSON **ensamblado** que se devuelve. Al pasarlo se recorta
/// la lista de procesos y se marca `truncated`. Acota el tamaño de la respuesta que
/// le llega al modelo, pase lo que pase.
const MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// La ventana de muestreo del %CPU: entre las dos lecturas de los contadores de
/// jiffies. Corta a propósito (lectura «instantánea»); es el único retardo del
/// turno.
const CPU_SAMPLE_WINDOW: Duration = Duration::from_millis(300);

/// De dónde salen los datos crudos de `/proc` y `/sys`. Rasgo angosto para que las
/// pruebas pongan uno de mentira sin tocar la máquina real (el camino principal de
/// prueba). Cada método devuelve el **contenido crudo**; las funciones puras de
/// abajo lo parsean.
///
/// El muestreo del %CPU llama a [`SystemSource::read_stat`] **dos veces** (una
/// antes de la ventana y otra después) y a [`SystemSource::read_pid_stat`] **dos
/// veces por pid**, más una **tercera** lectura al leer `comm`/`cmdline` de los N
/// elegidos (para re-verificar el `starttime` contra el reúso de pid). Un
/// `SystemSource` de prueba devuelve la primera muestra en la primera llamada y la
/// segunda en las siguientes (con un contador interno), y así el delta —y con él el
/// `%cpu`— queda determinista; la tercera lectura de un pid elegido ve la misma
/// muestra que la segunda, salvo que la prueba quiera simular un reúso.
pub trait SystemSource: Send + Sync {
    /// `/proc/stat`: la línea `cpu` agregada y las `cpuN` por núcleo.
    fn read_stat(&self) -> Option<String>;
    /// `/proc/meminfo`: `MemTotal`, `MemAvailable`, `SwapTotal`, `SwapFree`.
    fn read_meminfo(&self) -> Option<String>;
    /// `/proc/loadavg`: las tres cargas (1, 5 y 15 minutos).
    fn read_loadavg(&self) -> Option<String>;
    /// Los pid de **todas** las entradas numéricas de `/proc`. El filtro por uid lo
    /// hace la habilidad con [`SystemSource::own_uid`] y [`SystemSource::pid_uid`],
    /// no esta lista: no se confía en `ProtectProc` para esconder los de otros.
    fn list_pids(&self) -> Vec<u32>;
    /// El uid efectivo del propio demonio: el dueño de los procesos que sí se
    /// informan.
    fn own_uid(&self) -> u32;
    /// El uid dueño de `/proc/<pid>` (el dueño del proceso), o `None` si no se puede
    /// determinar. `None` hace que el pid se descarte (*fail-closed*).
    fn pid_uid(&self, pid: u32) -> Option<u32>;
    /// `/proc/<pid>/stat`: los tiempos (utime, stime), el rss y el `starttime`.
    fn read_pid_stat(&self, pid: u32) -> Option<String>;
    /// `/proc/<pid>/comm`: el nombre corto del proceso.
    fn read_pid_comm(&self, pid: u32) -> Option<String>;
    /// `/proc/<pid>/cmdline`: los argumentos **crudos**, ya separados por el NUL del
    /// archivo (sin el NUL final), cada uno un elemento. La redacción es a nivel de
    /// elemento, así que la fuente no los une. **Nunca** `exe`, `environ` ni `cwd`.
    fn read_pid_cmdline(&self, pid: u32) -> Option<Vec<String>>;
    /// Las fuentes de energía de `/sys/class/power_supply` (`BAT0`, `AC`, …).
    fn list_power_supply(&self) -> Vec<String>;
    /// Un atributo de una fuente de energía (`type`, `capacity`, `status`).
    fn read_power_supply_attr(&self, name: &str, attr: &str) -> Option<String>;
    /// Las interfaces de red de `/sys/class/net`.
    fn list_net_ifaces(&self) -> Vec<String>;
    /// Una estadística de una interfaz: `rx_bytes`/`tx_bytes` (bajo `statistics/`) u
    /// `operstate` (en la raíz de la interfaz). Nunca la IP ni la MAC.
    fn read_net_stat(&self, iface: &str, stat: &str) -> Option<String>;
}

/// El lector real: lee `/proc` y `/sys` con `std::fs`. Síncrono a propósito —son
/// pseudo-archivos del kernel, no tocan disco— y se corre en el contexto async
/// junto al `sleep` de la ventana de CPU.
pub struct ProcSource;

impl ProcSource {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ProcSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemSource for ProcSource {
    fn read_stat(&self) -> Option<String> {
        std::fs::read_to_string("/proc/stat").ok()
    }

    fn read_meminfo(&self) -> Option<String> {
        std::fs::read_to_string("/proc/meminfo").ok()
    }

    fn read_loadavg(&self) -> Option<String> {
        std::fs::read_to_string("/proc/loadavg").ok()
    }

    fn list_pids(&self) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse().ok())
            })
            .collect()
    }

    fn own_uid(&self) -> u32 {
        // SAFETY: `geteuid` no tiene precondiciones, no toca memoria del proceso y no
        // puede fallar.
        unsafe { libc::geteuid() }
    }

    fn pid_uid(&self, pid: u32) -> Option<u32> {
        use std::os::unix::fs::MetadataExt;
        // El dueño de `/proc/<pid>` es el dueño del proceso. Si no se puede leer
        // (carrera, permisos), se devuelve `None` y la habilidad descarta el pid.
        std::fs::metadata(format!("/proc/{pid}"))
            .ok()
            .map(|m| m.uid())
    }

    fn read_pid_stat(&self, pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
    }

    fn read_pid_comm(&self, pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()
    }

    fn read_pid_cmdline(&self, pid: u32) -> Option<Vec<String>> {
        use std::io::Read;
        // Se lee con un tope ([`CMDLINE_READ_CAP`]): no se carga entera una línea de
        // comandos gigante sólo para redactarla y recortarla después.
        let file = std::fs::File::open(format!("/proc/{pid}/cmdline")).ok()?;
        let mut raw = Vec::new();
        file.take(CMDLINE_READ_CAP).read_to_end(&mut raw).ok()?;
        // Los argumentos van separados por NUL, con un NUL final: se parten por NUL y
        // se descartan los vacíos del final (el que deja el NUL terminador, y uno más
        // si el tope cortó justo en un NUL). Cada elemento queda crudo para redactarlo
        // uno por uno.
        let argv: Vec<String> = String::from_utf8_lossy(&raw)
            .split('\0')
            .filter(|arg| !arg.is_empty())
            .map(str::to_owned)
            .collect();
        Some(argv)
    }

    fn list_power_supply(&self) -> Vec<String> {
        list_dir_names("/sys/class/power_supply")
    }

    fn read_power_supply_attr(&self, name: &str, attr: &str) -> Option<String> {
        // `name` viene de `list_power_supply` (entradas del propio directorio) y
        // `attr` es un literal fijo; aun así, nada con `/` para no salir del árbol.
        if name.contains('/') || attr.contains('/') {
            return None;
        }
        read_trimmed(&format!("/sys/class/power_supply/{name}/{attr}"))
    }

    fn list_net_ifaces(&self) -> Vec<String> {
        list_dir_names("/sys/class/net")
    }

    fn read_net_stat(&self, iface: &str, stat: &str) -> Option<String> {
        if iface.contains('/') || stat.contains('/') {
            return None;
        }
        // `operstate` vive en la raíz de la interfaz; `rx_bytes`/`tx_bytes`, bajo
        // `statistics/`.
        let path = if stat == "operstate" {
            format!("/sys/class/net/{iface}/{stat}")
        } else {
            format!("/sys/class/net/{iface}/statistics/{stat}")
        };
        read_trimmed(&path)
    }
}

/// Los nombres de las entradas de un directorio, **ordenados**, o vacío si no se
/// puede leer. Ordenados para que la selección sea determinista: el tope de
/// interfaces de red ([`MAX_NET_IFACES`]) no corta en un orden arbitrario, y la
/// batería elegida (la primera de tipo `Battery`) es siempre la misma.
fn list_dir_names(path: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect();
    names.sort_unstable();
    names
}

/// El contenido de un archivo de `/sys`, recortado, o `None` si no se puede leer.
fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

/// El tamaño de página del sistema, para pasar de páginas de rss a bytes. Usa
/// `sysconf`; si fallara, 4 KiB (el valor casi universal).
fn page_size_bytes() -> u64 {
    // SAFETY: `sysconf` con un parámetro constante no tiene precondiciones y no
    // toca memoria del proceso.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 {
        size as u64
    } else {
        4096
    }
}

// ── Funciones puras de parseo (testables sin E/S) ───────────────────────────────

/// Los tiempos agregados de CPU de `/proc/stat`: el total y el ocioso, en jiffies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    /// `user + nice + system + idle + iowait + irq + softirq + steal`.
    pub total: u64,
    /// `idle + iowait`.
    pub idle: u64,
}

/// Parsea la línea `cpu` **agregada** de `/proc/stat` (la que no lleva número).
/// `total` suma sólo los ocho primeros campos —`user, nice, system, idle, iowait,
/// irq, softirq, steal`—: `guest` y `guest_nice` no se suman porque el kernel ya
/// los cuenta dentro de `user`/`nice`. `None` si no está la línea o no tiene los
/// campos mínimos.
pub fn parse_cpu_times(stat: &str) -> Option<CpuTimes> {
    for line in stat.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("cpu") {
            continue;
        }
        let values: Vec<u64> = fields.filter_map(|value| value.parse().ok()).collect();
        if values.len() < 4 {
            return None;
        }
        let idle = values[3] + values.get(4).copied().unwrap_or(0);
        let total: u64 = values.iter().take(8).sum();
        return Some(CpuTimes { total, idle });
    }
    None
}

/// Cuántos núcleos lógicos ve el kernel: las líneas `cpuN` (con número) de
/// `/proc/stat`. Al menos 1 (si no hay ninguna, se normaliza a 1 para no dividir
/// por cero).
pub fn parse_cpu_count(stat: &str) -> usize {
    let count = stat
        .lines()
        .filter(|line| {
            line.strip_prefix("cpu")
                .and_then(|rest| rest.chars().next())
                .is_some_and(|first| first.is_ascii_digit())
        })
        .count();
    count.max(1)
}

/// Los tiempos, el rss y el `starttime` de un proceso, de `/proc/<pid>/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PidStat {
    /// `utime + stime`, en jiffies.
    pub jiffies: u64,
    /// El rss, en páginas (campo 24).
    pub rss_pages: u64,
    /// `starttime` (campo 22): los jiffies desde el arranque del sistema en que
    /// arrancó el proceso. Es la **identidad** del pid entre muestras: si cambia, el
    /// pid se reusó para otro proceso y la entrada se descarta.
    pub starttime: u64,
}

/// Parsea `/proc/<pid>/stat`. El `comm` (campo 2) va entre paréntesis y **puede
/// traer espacios y paréntesis**, así que se parsea desde el **último** `)`: lo que
/// sigue son los campos 3 en adelante, separados por espacios. De ahí salen
/// `utime` (campo 14), `stime` (campo 15), `starttime` (campo 22) y `rss` (campo
/// 24). `None` si falta el `)` o los tiempos no se pueden leer.
pub fn parse_pid_stat(stat: &str) -> Option<PidStat> {
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // `fields[0]` es el campo 3 (el estado); `fields[i]` es el campo `i + 3`.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let starttime: u64 = fields
        .get(19)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let rss_pages: u64 = fields
        .get(21)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    Some(PidStat {
        jiffies: utime + stime,
        rss_pages,
        starttime,
    })
}

/// El `comm` de `/proc/<pid>/stat` (entre el primer `(` y el último `)`), por si no
/// se pudo leer `/proc/<pid>/comm`.
pub fn comm_from_stat(stat: &str) -> Option<String> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    (close > open).then(|| stat[open + 1..close].to_owned())
}

/// La información de memoria de `/proc/meminfo`, en kB. Lo que falte queda en 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemInfo {
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
    pub swap_total_kb: u64,
    pub swap_free_kb: u64,
}

/// Parsea `/proc/meminfo`. Cada campo se busca por su clave exacta (con los dos
/// puntos), y se toma el primer número de la línea.
pub fn parse_meminfo(text: &str) -> MemInfo {
    MemInfo {
        mem_total_kb: meminfo_value(text, "MemTotal:").unwrap_or(0),
        mem_available_kb: meminfo_value(text, "MemAvailable:").unwrap_or(0),
        swap_total_kb: meminfo_value(text, "SwapTotal:").unwrap_or(0),
        swap_free_kb: meminfo_value(text, "SwapFree:").unwrap_or(0),
    }
}

/// El número de una línea de `/proc/meminfo` con la clave `key` (que incluye los
/// dos puntos, p. ej. `"MemTotal:"`).
fn meminfo_value(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
}

/// Las tres cargas de `/proc/loadavg` (1, 5 y 15 minutos). `None` si no se pueden
/// leer las tres.
pub fn parse_loadavg(text: &str) -> Option<(f64, f64, f64)> {
    let mut fields = text.split_whitespace();
    let load1 = fields.next()?.parse().ok()?;
    let load5 = fields.next()?.parse().ok()?;
    let load15 = fields.next()?.parse().ok()?;
    Some((load1, load5, load15))
}

/// El `%cpu` global en la ventana: `(1 - Δidle/Δtotal) * 100`, acotado a 0..=100.
/// Con `Δtotal` cero (dos muestras iguales) devuelve 0.
pub fn global_cpu_percent(idle_delta: u64, total_delta: u64) -> f64 {
    if total_delta == 0 {
        return 0.0;
    }
    let busy = total_delta.saturating_sub(idle_delta) as f64;
    round1((busy / total_delta as f64 * 100.0).clamp(0.0, 100.0))
}

/// El `%cpu` de un proceso: `Δ(utime+stime) / Δtotal * núcleos * 100`, normalizado
/// al total de CPUs como muestra `top` por omisión (un proceso que satura un núcleo
/// da ~100 %). Con `Δtotal` cero devuelve 0.
pub fn process_cpu_percent(pid_delta: u64, total_delta: u64, cpu_count: usize) -> f64 {
    if total_delta == 0 {
        return 0.0;
    }
    let cpus = cpu_count.max(1) as f64;
    round1(pid_delta as f64 / total_delta as f64 * cpus * 100.0)
}

/// El `%` de memoria usado: `(total - available) / total * 100`, acotado a 0..=100.
/// Con `total` cero devuelve 0. Sirve para la RAM (`MemTotal`/`MemAvailable`) y para
/// el swap (`SwapTotal`/`SwapFree`).
pub fn used_percent(total_kb: u64, free_kb: u64) -> f64 {
    if total_kb == 0 {
        return 0.0;
    }
    let used = total_kb.saturating_sub(free_kb.min(total_kb)) as f64;
    round1((used / total_kb as f64 * 100.0).clamp(0.0, 100.0))
}

/// El `%` de memoria de un proceso: su rss sobre `MemTotal`. Con `MemTotal` cero
/// devuelve 0.
pub fn process_mem_percent(rss_pages: u64, page_size: u64, mem_total_kb: u64) -> f64 {
    if mem_total_kb == 0 {
        return 0.0;
    }
    let rss_kb = rss_pages.saturating_mul(page_size) / 1024;
    round1((rss_kb as f64 / mem_total_kb as f64 * 100.0).clamp(0.0, 100.0))
}

/// Redondea a un decimal: las tasas se muestran, no se encadenan, y así el número
/// queda estable para las pruebas.
fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Los términos que marcan una clave o bandera como sensible. Se comparan por
/// **inclusión** sobre el nombre normalizado (ver [`normalize_key`]), así
/// `DB_PASSWORD`, `--api-key` o `access_token` caen igual que `password`. Se
/// equivoca hacia **sobre-redactar**, el lado seguro (igual que el módulo de
/// filtro): tachar de más no filtra nada, tachar de menos sí.
const SENSITIVE_TERMS: &[&str] = &[
    "password",
    "passwd",
    "pass",
    "pwd",
    "token",
    "secret",
    "apikey",
    "accesstoken",
    "clientsecret",
    "key",
    "clave",
    "contraseña",
    "contrasena",
    "pin",
];

/// Normaliza el nombre de una clave/bandera para compararlo: le saca los guiones
/// del principio, lo pasa a minúsculas y le quita `-`, `_` y espacios. Así
/// `--api-key`, `API_KEY` y `apikey` quedan todos `apikey`.
fn normalize_key(name: &str) -> String {
    name.trim_start_matches('-')
        .to_lowercase()
        .replace(['-', '_', ' '], "")
}

/// Si el nombre de una clave o bandera es sensible (contiene alguno de
/// [`SENSITIVE_TERMS`] ya normalizado).
fn is_sensitive_name(name: &str) -> bool {
    let norm = normalize_key(name);
    !norm.is_empty() && SENSITIVE_TERMS.iter().any(|term| norm.contains(term))
}

/// Tacha los secretos de una línea de comandos **a nivel de argumento**, antes de
/// unir con espacios, para que un valor con espacios (`--password "violet meadow"`,
/// un argumento entero) no deje escapar la segunda palabra. Reglas, por elemento:
///
/// - `--clave valor` (bandera sensible suelta): el valor es el **siguiente**
///   elemento completo, que se reemplaza entero por [`REDACTED`].
/// - `--clave=valor` y `CLAVE=valor` (clave sensible con `=`): se tacha todo lo que
///   va después del primer `=`.
/// - `-p<valor>` pegado (la contraseña de mysql): se tacha el valor pegado y queda
///   `-p«oculto»`. Sensible a mayúsculas: `-p` es la contraseña, `-P` es el puerto.
///
/// Después se une con espacios y se pasa por [`redact_secrets`] de la memoria, que
/// cubre lo que no tiene forma de bandera: `clave:valor`, base64, tarjetas y URL con
/// credenciales. El mismo marcador [`REDACTED`] deja la salida uniforme. Todo esto
/// corre **antes** de [`truncate_bytes`], para que un secreto cortado a la mitad por
/// el recorte nunca quede visible.
fn redact_cmdline(argv: &[String]) -> String {
    let mut out: Vec<String> = Vec::with_capacity(argv.len());
    let mut redact_next = false;
    for arg in argv {
        if redact_next {
            out.push(REDACTED.to_owned());
            redact_next = false;
            continue;
        }
        // `--clave=valor` o `CLAVE=valor`: se tacha lo que sigue al primer `=`.
        if let Some((key, _)) = arg.split_once('=') {
            if is_sensitive_name(key) {
                out.push(format!("{key}={REDACTED}"));
            } else {
                out.push(arg.clone());
            }
            continue;
        }
        // `-p<valor>` pegado de mysql: antes del chequeo de bandera suelta, porque
        // `-psecret` normaliza a algo que «contiene» un término sensible y no hay que
        // tratarlo como bandera que se come el siguiente argumento.
        if arg.starts_with("-p") && !arg.starts_with("--") && arg.len() > 2 {
            out.push(format!("-p{REDACTED}"));
            continue;
        }
        // Bandera sensible suelta (`--password`, `--token`, …): el valor es el
        // siguiente elemento. Se exige el doble guion para no comerse el argumento
        // que sigue a una opción corta cualquiera.
        if arg.starts_with("--") && is_sensitive_name(arg) {
            out.push(arg.clone());
            redact_next = true;
            continue;
        }
        out.push(arg.clone());
    }
    redact_secrets(&out.join(" "))
}

/// Recorta `text` a `max` bytes respetando los límites de carácter (no parte un
/// carácter multibyte por la mitad).
fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Cómo ordenar la lista de procesos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Cpu,
    Memory,
}

/// Una muestra barata de un proceso, de la segunda lectura de `/proc/<pid>/stat`:
/// lo justo para ordenar el top-N **por el valor crudo** (jiffies del delta para CPU,
/// páginas de rss para memoria) sin leer todavía `comm`, `cmdline` ni redactar nada.
/// `comm` guarda el nombre corto del propio `stat` como respaldo, por si luego no se
/// puede leer `/proc/<pid>/comm`.
struct ProcSample {
    pid: u32,
    /// `Δ(utime+stime)` en jiffies (segunda muestra menos la primera). La métrica
    /// cruda de CPU: ordenar por esto empata sólo ante consumo igual de verdad, no
    /// por el redondeo del porcentaje.
    cpu_jiffies: u64,
    /// El rss en páginas. La métrica cruda de memoria.
    rss_pages: u64,
    /// El `starttime` de la primera muestra: la identidad del pid. Al leer
    /// `comm`/`cmdline` de los N elegidos se re-lee el `stat` y, si el `starttime`
    /// cambió, el pid se reusó y la entrada se descarta.
    starttime: u64,
    /// El `comm` del `stat`, de respaldo para el nombre.
    comm: String,
}

/// La habilidad de estado del sistema. Guarda la fuente (real o de prueba).
pub struct SystemStatusSkill {
    source: Arc<dyn SystemSource>,
}

impl SystemStatusSkill {
    pub fn new(source: Arc<dyn SystemSource>) -> Self {
        Self { source }
    }

    /// `processes`: opcional, por omisión [`DEFAULT_PROCESSES`], recortado a
    /// 0..=[`MAX_PROCESSES`] (0 = sin lista de procesos). Un valor que no es número
    /// es `InvalidArgs`.
    fn parse_processes(args: &Value) -> Result<usize, Error> {
        match args.get("processes") {
            None | Some(Value::Null) => Ok(DEFAULT_PROCESSES),
            Some(value) => {
                let number = as_int(value)
                    .ok_or_else(|| Error::InvalidArgs("«processes» no es un número.".into()))?;
                Ok(number.clamp(0, MAX_PROCESSES as i64) as usize)
            }
        }
    }

    /// `sort_by`: opcional, `"cpu"` o `"memory"`, por omisión `"memory"`
    /// (determinista). Otro valor o algo que no es texto es `InvalidArgs`.
    fn parse_sort_by(args: &Value) -> Result<SortBy, Error> {
        match args.get("sort_by") {
            None | Some(Value::Null) => Ok(SortBy::Memory),
            Some(Value::String(value)) => match value.trim() {
                "cpu" => Ok(SortBy::Cpu),
                "memory" => Ok(SortBy::Memory),
                _ => Err(Error::InvalidArgs(
                    "«sort_by» tiene que ser «cpu» o «memory».".into(),
                )),
            },
            Some(_) => Err(Error::InvalidArgs("«sort_by» no es texto.".into())),
        }
    }

    async fn read_system_status(&self, args: &Value) -> Result<ToolOutcome, Error> {
        let processes = Self::parse_processes(args)?;
        let sort_by = Self::parse_sort_by(args)?;

        // Los pids se enumeran y se **filtran por uid** ANTES de muestrear los
        // contadores, para que las dos pasadas de jiffies queden pegadas a sus dos
        // lecturas de `/proc/stat` y el delta del proceso se divida por el mismo
        // intervalo que el total. El filtro es la frontera de privacidad (ver el
        // encabezado): sólo los procesos del propio uid, *fail-closed* —si no se puede
        // saber el dueño del pid, se descarta—.
        let pids: Vec<u32> = if processes > 0 {
            let own = self.source.own_uid();
            self.source
                .list_pids()
                .into_iter()
                .filter(|&pid| self.source.pid_uid(pid) == Some(own))
                .collect()
        } else {
            Vec::new()
        };

        // Primera muestra de la ventana de CPU: `/proc/stat` y, pegado, el `stat` de
        // cada pid (jiffies + starttime).
        let stat_before = self.source.read_stat();
        let before: HashMap<u32, PidStat> = pids
            .iter()
            .filter_map(|&pid| {
                let raw = self.source.read_pid_stat(pid)?;
                Some((pid, parse_pid_stat(&raw)?))
            })
            .collect();

        tokio::time::sleep(CPU_SAMPLE_WINDOW).await;

        // Segunda muestra, también pegada: `/proc/stat` y el `stat` de cada pid. De
        // acá salen los `ProcSample` (el delta de jiffies y el rss), descartando el
        // pid cuyo `starttime` cambió entre muestras (se reusó para otro proceso) y el
        // que no estaba en la primera muestra o desapareció.
        let stat_after = self.source.read_stat();
        let mut samples: Vec<ProcSample> = Vec::new();
        for &pid in &pids {
            let Some(raw) = self.source.read_pid_stat(pid) else {
                continue;
            };
            let Some(stat) = parse_pid_stat(&raw) else {
                continue;
            };
            let Some(first) = before.get(&pid) else {
                continue; // no estaba en la primera muestra
            };
            if first.starttime != stat.starttime {
                continue; // el pid se reusó: no es el mismo proceso
            }
            samples.push(ProcSample {
                pid,
                cpu_jiffies: stat.jiffies.saturating_sub(first.jiffies),
                rss_pages: stat.rss_pages,
                starttime: first.starttime,
                comm: comm_from_stat(&raw).unwrap_or_default(),
            });
        }

        // Deltas del sistema (de las dos muestras de `/proc/stat`). Si alguna no se
        // pudo leer/parsear, el `%cpu` va `null`, no 0: un 0 legítimo (contadores
        // leídos, delta cero) y un «no se pudo leer» no se confunden.
        let cpu_before = stat_before.as_deref().and_then(parse_cpu_times);
        let cpu_after = stat_after.as_deref().and_then(parse_cpu_times);
        let (total_delta, idle_delta) = match (cpu_before, cpu_after) {
            (Some(a), Some(b)) => (
                b.total.saturating_sub(a.total),
                b.idle.saturating_sub(a.idle),
            ),
            _ => (0, 0),
        };
        let cpu_readable = cpu_before.is_some() && cpu_after.is_some();
        let cpu_percent = if cpu_readable {
            json!(global_cpu_percent(idle_delta, total_delta))
        } else {
            Value::Null
        };
        let cpu_count = stat_after
            .as_deref()
            .or(stat_before.as_deref())
            .map(parse_cpu_count)
            .unwrap_or(1);

        // Si `/proc/meminfo` no se puede leer, los campos de memoria van `null` (no
        // 0): «no disponible nunca roto» (decisión 2).
        let meminfo = self.source.read_meminfo().as_deref().map(parse_meminfo);
        let memory = match meminfo {
            Some(mi) => json!({
                "total_kb": mi.mem_total_kb,
                "available_kb": mi.mem_available_kb,
                "used_percent": used_percent(mi.mem_total_kb, mi.mem_available_kb),
                "swap_used_percent": used_percent(mi.swap_total_kb, mi.swap_free_kb),
            }),
            None => json!({
                "total_kb": Value::Null,
                "available_kb": Value::Null,
                "used_percent": Value::Null,
                "swap_used_percent": Value::Null,
            }),
        };
        let mem_total_kb = meminfo.map(|mi| mi.mem_total_kb).unwrap_or(0);

        // Si `/proc/loadavg` no parsea, las cargas van como `null` (no 0.0): «no
        // disponible nunca roto» (decisión 2), sin fingir una carga cero.
        let (load1, load5, load15) = match self
            .source
            .read_loadavg()
            .as_deref()
            .and_then(parse_loadavg)
        {
            Some((one, five, fifteen)) => (json!(one), json!(five), json!(fifteen)),
            None => (Value::Null, Value::Null, Value::Null),
        };

        let cpu = json!({
            "percent": cpu_percent,
            "load1": load1,
            "load5": load5,
            "load15": load15,
        });

        let battery = self.battery_status();
        let network = self.network_status();
        let process_values = self.process_list(
            samples,
            total_delta,
            cpu_readable,
            cpu_count,
            mem_total_kb,
            sort_by,
            processes,
        );

        let json = assemble(&cpu, &memory, &battery, &network, process_values);
        Ok(ToolOutcome::Result(json))
    }

    /// La batería, si hay: busca una fuente de energía de tipo `Battery` y devuelve
    /// su carga y estado. Sin batería, `{"present": false}` (no un error):
    /// «no disponible nunca roto» (decisión 2).
    fn battery_status(&self) -> Value {
        for name in self.source.list_power_supply() {
            let kind = self
                .source
                .read_power_supply_attr(&name, "type")
                .unwrap_or_default();
            if !kind.trim().eq_ignore_ascii_case("Battery") {
                continue;
            }
            let percent = self
                .source
                .read_power_supply_attr(&name, "capacity")
                .and_then(|value| value.trim().parse::<u64>().ok());
            let status = self
                .source
                .read_power_supply_attr(&name, "status")
                .map(|value| value.trim().to_owned())
                .unwrap_or_default();
            return json!({ "present": true, "percent": percent, "status": status });
        }
        json!({ "present": false })
    }

    /// Las interfaces de red (sin `lo`, hasta [`MAX_NET_IFACES`]): nombre, si está
    /// activa (`operstate == up`) y los bytes recibidos y enviados. Nunca la IP ni
    /// la MAC. Sin red, lista vacía (no un error).
    fn network_status(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for iface in self.source.list_net_ifaces() {
            if iface == "lo" {
                continue;
            }
            if out.len() >= MAX_NET_IFACES {
                break;
            }
            // `up` va `null` si no se puede leer `operstate`, no `false`: no se afirma
            // que esté caída cuando no se sabe. Los contadores, igual (decisión 2).
            let up = match self.source.read_net_stat(&iface, "operstate") {
                Some(value) => json!(value.trim().eq_ignore_ascii_case("up")),
                None => Value::Null,
            };
            let rx_bytes = self.net_counter(&iface, "rx_bytes");
            let tx_bytes = self.net_counter(&iface, "tx_bytes");
            out.push(json!({
                "name": iface,
                "up": up,
                "rx_bytes": rx_bytes,
                "tx_bytes": tx_bytes,
            }));
        }
        out
    }

    /// Un contador de red (`rx_bytes`/`tx_bytes`) como número, o `null` si no se puede
    /// leer o parsear.
    fn net_counter(&self, iface: &str, stat: &str) -> Value {
        match self
            .source
            .read_net_stat(iface, stat)
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            Some(number) => json!(number),
            None => Value::Null,
        }
    }

    /// Los procesos que más consumen, ordenados por `sort_by` y recortados a `limit`.
    ///
    /// Recibe las muestras ya tomadas (las dos pasadas de la ventana de CPU, pegadas
    /// a las lecturas de `/proc/stat`), para no leer ni redactar lo que se va a
    /// descartar: se **ordena por el valor crudo** (jiffies o rss, no el porcentaje
    /// redondeado, para no empatar de más) y se recorta a `limit`. Recién de esos N se
    /// lee `comm`/`cmdline`; antes se **re-lee el `stat`** y, si el `starttime` cambió
    /// (o el proceso desapareció), la entrada se descarta —el pid se reusó entre la
    /// ventana y esta lectura—. La línea de comandos se redacta y recorta; si queda
    /// vacía, se usa el nombre corto.
    ///
    /// `cpu_readable` falso (no se pudo leer `/proc/stat`) deja `cpu_percent` en
    /// `null`; `mem_total_kb` cero (no se pudo leer `/proc/meminfo`) deja
    /// `mem_percent` en `null`. «No disponible nunca roto» (decisión 2).
    #[allow(clippy::too_many_arguments)]
    fn process_list(
        &self,
        mut samples: Vec<ProcSample>,
        total_delta: u64,
        cpu_readable: bool,
        cpu_count: usize,
        mem_total_kb: u64,
        sort_by: SortBy,
        limit: usize,
    ) -> Vec<Value> {
        // Orden descendente por la **métrica cruda** (sin redondear); a empate real,
        // por pid ascendente, para que la lista sea determinista.
        samples.sort_by(|a, b| {
            let key = match sort_by {
                SortBy::Cpu => b.cpu_jiffies.cmp(&a.cpu_jiffies),
                SortBy::Memory => b.rss_pages.cmp(&a.rss_pages),
            };
            key.then(a.pid.cmp(&b.pid))
        });
        samples.truncate(limit);

        // Sólo de los N elegidos se lee `comm`/`cmdline`. Antes se re-verifica el
        // `starttime`: si cambió (o el `stat` ya no se lee), el pid se reusó y la
        // entrada se descarta, para no pegarle el nombre de otro proceso.
        let page_size = page_size_bytes();
        samples
            .into_iter()
            .filter_map(|sample| {
                let current = self
                    .source
                    .read_pid_stat(sample.pid)
                    .and_then(|raw| parse_pid_stat(&raw))?;
                if current.starttime != sample.starttime {
                    return None;
                }
                let name = self
                    .source
                    .read_pid_comm(sample.pid)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .unwrap_or(sample.comm);
                let cmdline = self
                    .source
                    .read_pid_cmdline(sample.pid)
                    .map(|argv| truncate_bytes(&redact_cmdline(&argv), MAX_CMDLINE_BYTES))
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| name.clone());
                let cpu_percent = if cpu_readable {
                    json!(process_cpu_percent(
                        sample.cpu_jiffies,
                        total_delta,
                        cpu_count
                    ))
                } else {
                    Value::Null
                };
                let mem_percent = if mem_total_kb > 0 {
                    json!(process_mem_percent(
                        sample.rss_pages,
                        page_size,
                        mem_total_kb
                    ))
                } else {
                    Value::Null
                };
                Some(json!({
                    "pid": sample.pid,
                    "name": name,
                    "cpu_percent": cpu_percent,
                    "mem_percent": mem_percent,
                    "cmdline": cmdline,
                }))
            })
            .collect()
    }
}

/// Un argumento numérico como entero, tolerando que el modelo mande un flotante
/// entero (`5.0`): se redondea. `None` si no es número.
fn as_int(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f.round() as i64))
}

/// Arma el JSON final. Si pasa [`MAX_OUTPUT_BYTES`], recorta la lista de procesos
/// desde el final (los de menor consumo) y marca `truncated`, para que la respuesta
/// nunca crezca sin tope.
fn assemble(
    cpu: &Value,
    memory: &Value,
    battery: &Value,
    network: &[Value],
    mut processes: Vec<Value>,
) -> String {
    let mut truncated = false;
    loop {
        let result = json!({
            "cpu": cpu,
            "memory": memory,
            "battery": battery,
            "network": network,
            "processes": processes,
            "truncated": truncated,
        });
        let serialized = result.to_string();
        if serialized.len() <= MAX_OUTPUT_BYTES || processes.is_empty() {
            return serialized;
        }
        processes.pop();
        truncated = true;
    }
}

impl Skill for SystemStatusSkill {
    fn domain(&self) -> &'static str {
        DOMAIN_STATUS
    }

    fn permission(&self) -> &'static str {
        PERMISSION_STATUS
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![tool(
            "read_system_status",
            "Lee cómo está la máquina: uso de CPU y de memoria, carga, batería, \
             interfaces de red y los procesos que más consumen. Sólo lectura, directo \
             del sistema. Útil para diagnosticar un problema de rendimiento (la máquina \
             lenta, algo que consume de más).",
            json!({
                "processes": {"type": "integer", "description": "Cuántos de los procesos que más consumen traer (hasta 20, 0 para ninguno). Por omisión 5."},
                "sort_by": {"type": "string", "description": "Cómo ordenar los procesos: «memory» (por omisión) o «cpu»."}
            }),
            &[],
        )]
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
        _ctx: &'a SkillCtx,
    ) -> BoxFuture<'a, Result<ToolOutcome, Error>> {
        Box::pin(async move {
            match name {
                "read_system_status" => self.read_system_status(args).await,
                other => Err(Error::InvalidArgs(format!(
                    "el estado del sistema no tiene una herramienta «{other}»"
                ))),
            }
        })
    }

    fn probe(&self) -> BoxFuture<'_, bool> {
        // Barato y sin la ventana de CPU: que `/proc/stat` y `/proc/meminfo` estén y
        // parseen. La batería y la red ausentes NO vuelven la capacidad no
        // disponible: degradan dentro del resultado.
        Box::pin(async move {
            let stat_ok = self
                .source
                .read_stat()
                .as_deref()
                .and_then(parse_cpu_times)
                .is_some();
            let mem_ok = self
                .source
                .read_meminfo()
                .as_deref()
                .map(|text| parse_meminfo(text).mem_total_kb > 0)
                .unwrap_or(false);
            stat_ok && mem_ok
        })
    }
}

#[cfg(test)]
#[path = "system_tests.rs"]
mod tests;
