//! El catálogo cerrado de atajos, aislado en su propio archivo.
//!
//! Es una **tabla de datos** declarativa: cada entrada tiene la misma forma
//! (una [`Action`](super::Action) y sus frases). El detector de duplicación de
//! Sonar (CPD) lee esa uniformidad como repetición y hace fallar la puerta, un
//! falso positivo sobre datos, no sobre lógica. Por eso el catálogo vive acá y
//! `shortcuts_catalog.rs` se excluye de `sonar.cpd.exclusions` (el mismo criterio
//! con el que ya se excluyen los archivos de pruebas); la lógica de la capa
//! sigue en `shortcuts.rs`, bajo CPD. La verdadera fuente de la verdad de qué
//! atajos existen sigue siendo esta constante en el binario.

use super::{Action, Effect};

/// El catálogo cerrado: cada acción y sus frases de disparo por omisión (en
/// español, voseo rioplatense y formas neutras). Las frases se escriben tal cual
/// se dicen; se normalizan al armar el índice ([`super::normalize_phrase`]), así que acá
/// pueden llevar acentos, mayúsculas y signos. Otros idiomas y más formas se
/// suman desde el archivo de la carpeta de estado, sin tocar el catálogo.
///
/// Sólo métodos de `org.vasak.os.Desktop` que existen hoy. `OpenAssistant` queda
/// fuera a propósito (abrir Lince desde una charla con Lince no aporta), y
/// `PresentApp`/`PresentWindow` también: piden un argumento y sólo enfocan una
/// ventana ya abierta (no lanzan), lo que haría un atajo que miente cuando la app
/// está cerrada.
pub(super) static CATALOG: &[(Action, &[&str])] = &[
    (
        Action {
            key: "open_menu",
            member: "OpenMenu",
            effect: Effect::Direct,
            message: "Abrí o cerré el menú de aplicaciones.",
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
            message: "Abrí o cerré el centro de control.",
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
            message: "Abrí o cerré el historial del portapapeles.",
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
            message: "Abrí o cerré el lanzador.",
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
            message: "Abrí o cerré el selector de fondos.",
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
            message: "Abrí o cerré el menú de sesión.",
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
