//! Los atajos instantáneos: comandos deterministas que Lince resuelve por
//! coincidencia de patrón **antes** de consultar al modelo y ejecuta por D-Bus
//! del escritorio. Más rápido, gratis y privado: el texto de la persona no viaja
//! al modelo ni al broker. Un pedido que no coincide con ningún atajo cae al
//! flujo normal con el modelo (es el camino de abajo en [`crate::service`]).
//!
//! # Por qué una capa previa y no una habilidad
//!
//! Una [`Skill`](super::Skill) es una herramienta que **el modelo** pide: para
//! que el modelo la llame, el turno ya pasó por el modelo. Los atajos son lo
//! contrario —resolver sin modelo—, así que viven como una capa que el servicio
//! consulta al principio de [`crate::service::AssistantService::chat_turn_with`],
//! sobre las mismas ayudas de D-Bus que las habilidades (`super::dbus`), no como
//! una habilidad.
//!
//! # El catálogo es cerrado
//!
//! Qué atajos hay y qué método de `org.vasak.os.Desktop` invoca cada uno es fijo
//! en el binario ([`CATALOG`]): no se pueden inventar acciones desde la
//! configuración. Lo único que se puede **extender** es el conjunto de frases que
//! disparan una acción del catálogo, y eso desde un archivo en la carpeta de
//! estado (`shortcuts.json`, ver [`load_extra_phrases`]), nunca desde `vasak.conf`
//! —el mismo criterio que la selección de proveedor (#67)—.
//!
//! El catálogo expone sólo las acciones de escritorio que **ya existen como
//! método D-Bus de sesión** de VasakOS: las de `org.vasak.os.Desktop` que publica
//! `vasak-desktop`. Las acciones que el issue menciona a modo de ejemplo —lanzar
//! una aplicación, volumen, brillo, nueva nota— **no** tienen hoy un método D-Bus
//! de sesión propio de VasakOS (el volumen va por `pactl`, el brillo por `logind`
//! en el bus de sistema, lanzar y «nueva nota» son comandos internos de cada app):
//! quedan fuera a propósito, no se inventa un endpoint (ver el README).
//!
//! # Reversible directo, irreversible con confirmación
//!
//! Un atajo reversible y sin datos de la persona (abrir el menú, el centro de
//! control, el lanzador) se ejecuta directo. Uno irreversible o sobre datos de la
//! persona (borrar el historial de tiempo de pantalla) **no**: pasa por la misma
//! confirmación en código que las acciones de las habilidades
//! ([`ToolOutcome::Pending`](super::ToolOutcome)), y la persona la confirma antes
//! de que ocurra.
//!
//! # La verificación del dueño del nombre (#5, #46)
//!
//! `vasak-desktop` toma `org.vasak.os.Desktop` sin `DO_NOT_QUEUE`, así que el
//! nombre es reclamable por otro proceso de la sesión. Antes de invocar un método
//! se resuelve el dueño del nombre y se comprueba que su proceso corre en el
//! cgroup de `vasak-desktop.service` (la unidad de usuario a la que lo mapea
//! systemd), reusando la función pura [`cgroup_is_service`] del protocolo. Falla
//! cerrado: si no se puede verificar al dueño, no se invoca nada. Es la misma
//! defensa en capas, y los mismos límites, que la verificación que hace un cliente
//! del asistente (ver el doc de `cgroup_is_service`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::dbus::{backend_error, call_with_timeout, CALL_TIMEOUT};
use super::SendAction;
use crate::backend::BoxFuture;
use crate::memory::filter::normalize_terms;
use vasak_assistant_protocol::{cgroup_is_service, Error, PendingAction};

/// El nombre del servicio del escritorio en el bus de **sesión**, dónde vive su
/// objeto y la unidad de usuario a la que systemd lo mapea (para verificar al
/// dueño del nombre). El servicio despacha por nombre de método y no filtra por
/// ruta ni interfaz, pero se usan las convencionales —las mismas que usan los
/// demás clientes del escritorio— para que la llamada quede bien formada.
const DESKTOP_SERVICE: &str = "org.vasak.os.Desktop";
const DESKTOP_PATH: &str = "/org/vasak/os/Desktop";
const DESKTOP_UNIT: &str = "vasak-desktop.service";

/// La subcarpeta del asistente dentro de la carpeta de estado, y el archivo de
/// frases extra. El mismo criterio que la memoria y los reportes de diagnóstico.
const STATE_SUBDIR: &str = "vasak-assistant";
const PHRASES_FILE: &str = "shortcuts.json";

/// Qué clase de efecto tiene un atajo, y con eso si se ejecuta directo o pasa por
/// la confirmación de la persona.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    /// Reversible y sin datos de la persona: se ejecuta directo.
    Direct,
    /// Irreversible o sobre datos de la persona: pasa por [`ShortcutOutcome::Pending`].
    Confirm,
}

/// Una acción del catálogo cerrado de atajos.
#[derive(Debug, Clone, Copy)]
pub struct Action {
    /// La clase estable de la acción (`open_menu`, `clear_screen_time`): es la
    /// clave con la que el archivo de frases extra la referencia, el `kind` de la
    /// acción pendiente, y lo que miran las pruebas. En inglés, como todo
    /// identificador.
    key: &'static str,
    /// El método de `org.vasak.os.Desktop` que invoca. Todas las acciones del
    /// catálogo son métodos **sin argumentos**.
    member: &'static str,
    /// Si es reversible (directo) o pide confirmación.
    effect: Effect,
    /// El texto que se le muestra a la persona: el aviso de lo hecho cuando es
    /// directo, o el resumen que confirma cuando pide confirmación.
    message: &'static str,
}

/// El catálogo cerrado: cada acción y sus frases de disparo por omisión (en
/// español, voseo rioplatense y formas neutras). Las frases se escriben tal cual
/// se dicen; se normalizan al armar el índice ([`normalize_phrase`]), así que acá
/// pueden llevar acentos, mayúsculas y signos. Otros idiomas y más formas se
/// suman desde el archivo de la carpeta de estado, sin tocar el catálogo.
///
/// Sólo métodos de `org.vasak.os.Desktop` que existen hoy. `OpenAssistant` queda
/// fuera a propósito (abrir Lince desde una charla con Lince no aporta), y
/// `PresentApp`/`PresentWindow` también: piden un argumento y sólo enfocan una
/// ventana ya abierta (no lanzan), lo que haría un atajo que miente cuando la app
/// está cerrada.
static CATALOG: &[(Action, &[&str])] = &[
    (
        Action {
            key: "open_menu",
            member: "OpenMenu",
            effect: Effect::Direct,
            message: "Abrí el menú de aplicaciones.",
        },
        &[
            "abrí el menú",
            "abrir el menú",
            "mostrá el menú",
            "mostrame el menú",
            "menú de aplicaciones",
            "abrí el menú de aplicaciones",
        ],
    ),
    (
        Action {
            key: "open_control_center",
            member: "OpenControlCenter",
            effect: Effect::Direct,
            message: "Abrí el centro de control.",
        },
        &[
            "abrí el centro de control",
            "abrir el centro de control",
            "mostrá el centro de control",
            "centro de control",
            "configuración rápida",
        ],
    ),
    (
        Action {
            key: "open_clipboard",
            member: "OpenClipboard",
            effect: Effect::Direct,
            message: "Abrí el historial del portapapeles.",
        },
        &[
            "abrí el portapapeles",
            "abrir el portapapeles",
            "mostrá el portapapeles",
            "historial del portapapeles",
            "historial del porta papeles",
        ],
    ),
    (
        Action {
            key: "open_launcher",
            member: "OpenSearch",
            effect: Effect::Direct,
            message: "Abrí el lanzador.",
        },
        &[
            "abrí el lanzador",
            "abrir el lanzador",
            "abrí el buscador",
            "abrí la búsqueda",
            "buscar aplicaciones",
            "lanzador de aplicaciones",
        ],
    ),
    (
        Action {
            key: "open_wallpaper_picker",
            member: "OpenWallpaperPicker",
            effect: Effect::Direct,
            message: "Abrí el selector de fondos.",
        },
        &[
            "cambiar el fondo",
            "cambiar el fondo de pantalla",
            "abrí el selector de fondos",
            "elegir fondo de pantalla",
            "selector de fondos",
        ],
    ),
    (
        Action {
            key: "open_session_menu",
            member: "OpenSessionPopup",
            effect: Effect::Direct,
            message: "Abrí el menú de sesión.",
        },
        &[
            "abrí el menú de sesión",
            "menú de sesión",
            "menú de apagado",
            "opciones de apagado",
            "cerrar la sesión",
        ],
    ),
    (
        Action {
            key: "pause_wallpaper",
            member: "PauseWallpaper",
            effect: Effect::Direct,
            message: "Pausé el fondo animado.",
        },
        &[
            "pausá el fondo",
            "pausar el fondo",
            "pausá el fondo animado",
            "pausar el fondo animado",
        ],
    ),
    (
        Action {
            key: "resume_wallpaper",
            member: "ResumeWallpaper",
            effect: Effect::Direct,
            message: "Reanudé el fondo animado.",
        },
        &[
            "reanudá el fondo",
            "reanudar el fondo",
            "reanudá el fondo animado",
            "reanudar el fondo animado",
        ],
    ),
    (
        Action {
            key: "clear_screen_time",
            member: "ClearScreenTime",
            effect: Effect::Confirm,
            message: "Voy a borrar el historial de tiempo de pantalla. ¿Lo confirmás?",
        },
        &[
            "borrá mi tiempo de pantalla",
            "borrar el tiempo de pantalla",
            "borrá el historial de tiempo de pantalla",
            "borrar el historial de tiempo de pantalla",
            "limpiar el tiempo de pantalla",
        ],
    ),
];

/// Normaliza una frase para comparar: en minúsculas y sin diacríticos (reusando
/// [`normalize_terms`], el mismo criterio que la memoria y la ayuda), descartando
/// todo lo que no sea alfanumérico ni espacio y colapsando los espacios. Así
/// «¿Abrís el menú?» y «abri  el  menu» caen en la misma clave, y el emparejado es
/// por frase **completa** —no por subcadena—: un pedido más largo o distinto no
/// coincide y cae al modelo.
fn normalize_phrase(text: &str) -> String {
    normalize_terms(text)
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Cómo se le habla al escritorio para ejecutar un atajo. Es un rasgo para que las
/// pruebas inyecten uno de mentira y prueben la tabla frase→acción sin bus ni
/// escritorio real.
pub trait DesktopBus: Send + Sync {
    /// Invoca el método `member` (sin argumentos) de `org.vasak.os.Desktop`,
    /// **después** de verificar que el dueño del nombre es el escritorio real.
    /// Falla cerrado: si no se puede verificar al dueño, no invoca nada.
    fn invoke<'a>(&'a self, member: &'a str) -> BoxFuture<'a, Result<(), Error>>;
}

/// El [`DesktopBus`] real: le habla al escritorio por una conexión al bus de
/// sesión.
pub struct ZbusDesktop {
    connection: zbus::Connection,
}

impl ZbusDesktop {
    pub fn new(connection: zbus::Connection) -> Self {
        Self { connection }
    }
}

impl DesktopBus for ZbusDesktop {
    fn invoke<'a>(&'a self, member: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            verify_desktop_owner(&self.connection).await?;
            // Se espera respuesta a propósito: el escritorio contesta apenas
            // despacha (los métodos que siguen trabajando lo hacen en otra tarea),
            // así que un `Failed` sincrónico vuelve como error y se puede informar,
            // y el plazo evita quedar colgado si no contesta.
            call_with_timeout(
                CALL_TIMEOUT,
                self.connection.call_method(
                    Some(DESKTOP_SERVICE),
                    DESKTOP_PATH,
                    Some(DESKTOP_SERVICE),
                    member,
                    &(),
                ),
            )
            .await
            .map(|_message| ())
        })
    }
}

/// Comprueba que el dueño de `org.vasak.os.Desktop` en el bus de sesión es el
/// escritorio real —su proceso corre en el cgroup de `vasak-desktop.service`—
/// antes de invocarle un método. Falla cerrado ([`Error::AccessDenied`]) si no se
/// puede resolver el dueño, leer su pid o leer su cgroup, o si no coincide.
async fn verify_desktop_owner(connection: &zbus::Connection) -> Result<(), Error> {
    use zbus::names::BusName;

    let deny = |motivo: String| Error::AccessDenied(motivo);

    let bus = zbus::fdo::DBusProxy::new(connection)
        .await
        .map_err(backend_error)?;
    let service = BusName::try_from(DESKTOP_SERVICE)
        .map_err(|error| deny(format!("nombre del escritorio inválido: {error}")))?;
    let owner = bus.get_name_owner(service).await.map_err(|error| {
        deny(format!(
            "nadie es dueño de {DESKTOP_SERVICE}: el escritorio no está en el bus ({error})"
        ))
    })?;
    let pid = bus
        .get_connection_unix_process_id(BusName::Unique(owner.into()))
        .await
        .map_err(|error| deny(format!("no se pudo leer el pid del escritorio: {error}")))?;
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .map_err(|error| deny(format!("no se pudo leer el cgroup del escritorio: {error}")))?;
    if cgroup_is_service(&cgroup, DESKTOP_UNIT) {
        Ok(())
    } else {
        Err(deny(format!(
            "el dueño de {DESKTOP_SERVICE} no es {DESKTOP_UNIT}: no se ejecuta el atajo"
        )))
    }
}

/// Lo que produce resolver un atajo: o ya se ejecutó (reversible) y hay un texto
/// para la persona, o es una acción que la persona tiene que confirmar. Es el
/// análogo de [`ToolOutcome`](super::ToolOutcome) para los atajos; el servicio lo
/// convierte en una [`ChatReply`](vasak_assistant_protocol::ChatReply) igual que
/// con una herramienta.
pub enum ShortcutOutcome {
    /// Ya se ejecutó (o se intentó): el texto para la persona.
    Done(String),
    /// Una acción con efecto, a la espera de que la persona la confirme.
    Pending {
        action: PendingAction,
        execute: SendAction,
    },
}

/// La capa de atajos: el índice de frases→acción y con qué hablarle al
/// escritorio.
pub struct Shortcuts {
    /// Frase normalizada → índice en [`CATALOG`].
    by_phrase: HashMap<String, usize>,
    desktop: Arc<dyn DesktopBus>,
}

impl Shortcuts {
    /// Arma la capa con el catálogo de fábrica, sumándole las frases extra
    /// (`clave de acción → frases`) que vengan de la configuración. Una clave que
    /// no es del catálogo se ignora (el catálogo es cerrado); una frase que ya
    /// apunta a una acción no se repisa (gana la de fábrica), así el archivo no
    /// puede robarle una frase a otra acción.
    pub fn new(desktop: Arc<dyn DesktopBus>, extra: HashMap<String, Vec<String>>) -> Self {
        let mut by_phrase = HashMap::new();
        for (index, (_action, phrases)) in CATALOG.iter().enumerate() {
            for phrase in *phrases {
                by_phrase.entry(normalize_phrase(phrase)).or_insert(index);
            }
        }
        for (key, phrases) in extra {
            let Some(index) = CATALOG.iter().position(|(action, _)| action.key == key) else {
                continue;
            };
            for phrase in phrases {
                let normalized = normalize_phrase(&phrase);
                if normalized.is_empty() {
                    continue;
                }
                by_phrase.entry(normalized).or_insert(index);
            }
        }
        Self { by_phrase, desktop }
    }

    /// La acción del catálogo que dispara `content`, si alguna. El emparejado es
    /// por frase completa normalizada: un pedido más largo o distinto no coincide.
    pub fn match_action(&self, content: &str) -> Option<&'static Action> {
        let phrase = normalize_phrase(content);
        self.by_phrase.get(&phrase).map(|&index| &CATALOG[index].0)
    }

    /// Resuelve `content` como atajo. `None` si no coincide (el servicio sigue al
    /// modelo). `Some(...)` si coincide: un atajo que coincide **no** cae al
    /// modelo pase lo que pase —ni siquiera si falla al ejecutarse—, para que su
    /// texto nunca viaje al modelo. Una acción directa se ejecuta acá; una que
    /// pide confirmación vuelve como [`ShortcutOutcome::Pending`] para que el
    /// servicio la registre.
    pub async fn resolve(&self, content: &str, conversation_id: &str) -> Option<ShortcutOutcome> {
        let action = self.match_action(content)?;
        match action.effect {
            Effect::Confirm => {
                let desktop = self.desktop.clone();
                let member = action.member;
                let execute: SendAction = Box::new(move || {
                    Box::pin(async move {
                        desktop.invoke(member).await?;
                        Ok(None)
                    })
                });
                Some(ShortcutOutcome::Pending {
                    action: PendingAction::simple(
                        uuid::Uuid::new_v4().to_string(),
                        conversation_id.to_owned(),
                        action.key,
                        action.message.to_owned(),
                    ),
                    execute,
                })
            }
            Effect::Direct => {
                let text = match self.desktop.invoke(action.member).await {
                    Ok(()) => action.message.to_owned(),
                    Err(error) => {
                        // El error es del bus o del escritorio, no trae nada de la
                        // persona; se registra para el diario y a la persona se le
                        // da un aviso parejo, sin tecnicismos.
                        tracing::warn!(
                            member = action.member,
                            %error,
                            "no se pudo ejecutar un atajo instantáneo"
                        );
                        "No pude ejecutar ese atajo ahora.".to_owned()
                    }
                };
                Some(ShortcutOutcome::Done(text))
            }
        }
    }
}

/// Un [`DesktopBus`] que no hace nada: devuelve siempre un error de «no
/// disponible». Es el que lleva la capa de atajos por omisión (y el de las
/// pruebas que no ejercitan la ejecución): el emparejado de frases sigue
/// funcionando, pero ejecutar un atajo directo da el aviso parejo.
pub struct UnavailableDesktop;

impl DesktopBus for UnavailableDesktop {
    fn invoke<'a>(&'a self, _member: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Err(Error::Backend("el escritorio no está disponible".into())) })
    }
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self::new(Arc::new(UnavailableDesktop), HashMap::new())
    }
}

/// La carpeta de estado del asistente: `$STATE_DIRECTORY` (systemd) si está; si
/// no, la de XDG (`~/.local/state`) más `vasak-assistant`. Una base relativa se
/// descarta (`None`). El mismo criterio que la memoria y los reportes.
fn state_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("STATE_DIRECTORY").filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => dirs::state_dir()?.join(STATE_SUBDIR),
    };
    base.is_absolute().then_some(base)
}

/// Las frases extra que la persona haya puesto en `shortcuts.json` de la carpeta
/// de estado: un objeto JSON `{"clave de acción": ["frase", …]}`. Si no hay
/// archivo, no se puede leer o no parsea, se devuelve vacío y se usan sólo las
/// frases de fábrica (se anota el motivo, no se cae nada). **No recorre el home**
/// ni toca otra cosa: un único archivo de sólo lectura.
pub fn load_extra_phrases() -> HashMap<String, Vec<String>> {
    let Some(path) = state_dir().map(|dir| dir.join(PHRASES_FILE)) else {
        return HashMap::new();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        // Que no exista es lo normal (nadie puso frases extra); no se anota.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(error) => {
            tracing::warn!(?path, %error, "no se pudo leer shortcuts.json: se usan las frases de fábrica");
            return HashMap::new();
        }
    };
    match serde_json::from_str::<HashMap<String, Vec<String>>>(&text) {
        Ok(extra) => extra,
        Err(error) => {
            tracing::warn!(?path, %error, "shortcuts.json inválido: se usan las frases de fábrica");
            HashMap::new()
        }
    }
}

#[cfg(test)]
#[path = "shortcuts_tests.rs"]
mod tests;
