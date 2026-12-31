//! Pruebas de los atajos instantáneos.
//!
//! Las escribe el agente `qa` (regla del taller §3): la tabla frase→acción, que
//! un pedido sin atajo caiga al modelo, que un atajo irreversible pase por
//! confirmación y que un atajo directo que falla no caiga al modelo.
//!
//! Estas son pruebas **unitarias de la lógica nueva** (`normalize_phrase`,
//! `match_action`, `resolve`, `Shortcuts::new`): los símbolos no existen en la
//! base `45feb66`, así que su valor es cubrir esa lógica. Las de integración con
//! el motor de turnos (rojas contra la base por comportamiento) están en
//! `tests.rs`, sección «Atajos instantáneos».
//!
//! La verificación del dueño del nombre (`verify_desktop_owner`) necesita un bus
//! de sesión con un `org.vasak.os.Desktop` real y un `/proc/<pid>/cgroup` de una
//! unidad de systemd: no se puede probar de forma determinista acá. Lo que sí se
//! prueba es la función pura `cgroup_is_service` en el protocolo, y que
//! `UnavailableDesktop` falla cerrado.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use vasak_assistant_protocol::Error;

use super::*;

/// Un escritorio de mentira: anota cada `member` invocado y responde `Ok` o
/// `Err` según se haya armado.
struct FakeDesktop {
    invoked: Mutex<Vec<String>>,
    fails: bool,
}

impl FakeDesktop {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            invoked: Mutex::default(),
            fails: false,
        })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            invoked: Mutex::default(),
            fails: true,
        })
    }

    fn invoked(&self) -> Vec<String> {
        self.invoked.lock().clone()
    }
}

impl DesktopBus for FakeDesktop {
    fn invoke<'a>(&'a self, member: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        self.invoked.lock().push(member.to_owned());
        let fails = self.fails;
        Box::pin(async move {
            if fails {
                Err(Error::Backend("el escritorio no contesta".into()))
            } else {
                Ok(())
            }
        })
    }
}

fn shortcuts(desktop: Arc<FakeDesktop>) -> Shortcuts {
    Shortcuts::new(desktop, HashMap::new())
}

fn key_of(shortcuts: &Shortcuts, phrase: &str) -> Option<&'static str> {
    shortcuts.match_action(phrase).map(|action| action.key)
}

// ── normalize_phrase ────────────────────────────────────────────────────────────

#[test]
fn normalizar_quita_acentos_signos_mayusculas_y_colapsa_espacios() {
    assert_eq!(normalize_phrase("¿Abrí  el MENÚ?"), "abri el menu");
    assert_eq!(normalize_phrase("  abri\tel\nmenu!! "), "abri el menu");
    assert_eq!(normalize_phrase("¿¡?!"), "");
    assert_eq!(normalize_phrase(""), "");
}

// ── 1. Tabla frase → acción ─────────────────────────────────────────────────────

#[test]
fn cada_accion_del_catalogo_se_dispara_con_su_frase_aun_con_variaciones() {
    let table: &[(&str, &str)] = &[
        ("¿Abrí el MENÚ?", "open_menu"),
        ("abri  el menu", "open_menu"),
        ("Mostrame el menú.", "open_menu"),
        ("ABRÍ EL CENTRO DE CONTROL", "open_control_center"),
        ("configuracion rapida", "open_control_center"),
        ("abrí el portapapeles", "open_clipboard"),
        ("Historial del portapapeles!", "open_clipboard"),
        ("abrí el lanzador", "open_launcher"),
        ("abri la busqueda", "open_launcher"),
        ("Cambiar el fondo de pantalla", "open_wallpaper_picker"),
        ("selector de fondos", "open_wallpaper_picker"),
        ("menú de sesión", "open_session_menu"),
        ("opciones de apagado", "open_session_menu"),
        ("Pausá el fondo animado", "pause_wallpaper"),
        ("pausar el fondo", "pause_wallpaper"),
        ("reanudá el fondo", "resume_wallpaper"),
        ("Reanudar el fondo animado.", "resume_wallpaper"),
        ("borrá mi tiempo de pantalla", "clear_screen_time"),
        (
            "Borrar el historial de tiempo de pantalla",
            "clear_screen_time",
        ),
    ];
    let s = shortcuts(FakeDesktop::ok());
    for (phrase, key) in table {
        assert_eq!(key_of(&s, phrase), Some(*key), "{phrase}");
    }
    // Todas las acciones del catálogo quedan cubiertas por la tabla.
    for (action, _) in CATALOG {
        assert!(
            table.iter().any(|(_, key)| *key == action.key),
            "falta una frase de {}",
            action.key
        );
    }
}

#[test]
fn todas_las_frases_de_fabrica_disparan_su_propia_accion() {
    let s = shortcuts(FakeDesktop::ok());
    for (action, phrases) in CATALOG {
        for phrase in *phrases {
            assert_eq!(key_of(&s, phrase), Some(action.key), "{phrase}");
        }
    }
}

// ── 2. Lo que no es atajo no coincide ───────────────────────────────────────────

#[test]
fn un_pedido_que_no_es_atajo_no_coincide() {
    let s = shortcuts(FakeDesktop::ok());
    for phrase in [
        "¿cuántos correos tengo?",
        "contame un chiste",
        "",
        "   ",
        "¿?",
    ] {
        assert!(s.match_action(phrase).is_none(), "{phrase:?}");
    }
}

#[test]
fn el_emparejado_es_por_frase_completa_no_por_subcadena() {
    let s = shortcuts(FakeDesktop::ok());
    // Contiene una frase de fábrica, pero el pedido es otro: va al modelo.
    assert!(s
        .match_action("abrí el menú y mandale un correo a Ana")
        .is_none());
    assert!(s.match_action("por favor abrí el menú").is_none());
    assert!(s.match_action("abrí el").is_none());
    assert!(s.match_action("qué hace abrí el menú").is_none());
}

// ── 8. Invariante del catálogo ──────────────────────────────────────────────────

#[test]
fn las_frases_de_fabrica_no_colisionan_entre_acciones() {
    let mut seen: HashMap<String, &'static str> = HashMap::new();
    for (action, phrases) in CATALOG {
        assert!(!phrases.is_empty(), "{} sin frases", action.key);
        for phrase in *phrases {
            let normalized = normalize_phrase(phrase);
            assert!(
                !normalized.is_empty(),
                "{} tiene una frase vacía",
                action.key
            );
            if let Some(other) = seen.insert(normalized.clone(), action.key) {
                assert_eq!(
                    other, action.key,
                    "la frase «{normalized}» está en {other} y en {}",
                    action.key
                );
            }
        }
    }
}

#[test]
fn las_claves_y_los_metodos_del_catalogo_son_unicos() {
    let mut keys = std::collections::HashSet::new();
    let mut members = std::collections::HashSet::new();
    for (action, _) in CATALOG {
        assert!(keys.insert(action.key), "clave repetida {}", action.key);
        assert!(
            members.insert(action.member),
            "método repetido {}",
            action.member
        );
    }
}

#[test]
fn solo_clear_screen_time_pide_confirmacion() {
    for (action, _) in CATALOG {
        let expected = if action.key == "clear_screen_time" {
            Effect::Confirm
        } else {
            Effect::Direct
        };
        assert_eq!(action.effect, expected, "{}", action.key);
    }
}

// ── resolve ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn resolve_sin_coincidencia_devuelve_none_y_no_toca_el_escritorio() {
    let desktop = FakeDesktop::ok();
    let s = shortcuts(desktop.clone());
    assert!(s.resolve("contame un chiste", "c1").await.is_none());
    assert!(desktop.invoked().is_empty());
}

#[tokio::test]
async fn resolve_de_un_atajo_directo_invoca_el_metodo_y_devuelve_el_mensaje() {
    let desktop = FakeDesktop::ok();
    let s = shortcuts(desktop.clone());
    let outcome = s.resolve("¿Abrí el MENÚ?", "c1").await.unwrap();
    match outcome {
        ShortcutOutcome::Done(text) => assert_eq!(text, "Abrí o cerré el menú de aplicaciones."),
        ShortcutOutcome::Pending { .. } => panic!("un atajo directo no pide confirmación"),
    }
    assert_eq!(desktop.invoked(), vec!["OpenMenu".to_owned()]);
}

#[tokio::test]
async fn resolve_de_cada_atajo_directo_invoca_su_metodo() {
    for (action, phrases) in CATALOG {
        if action.effect != Effect::Direct {
            continue;
        }
        let desktop = FakeDesktop::ok();
        let s = shortcuts(desktop.clone());
        let outcome = s.resolve(phrases[0], "c1").await.unwrap();
        assert!(matches!(&outcome, ShortcutOutcome::Done(text) if text == action.message));
        assert_eq!(
            desktop.invoked(),
            vec![action.member.to_owned()],
            "{}",
            action.key
        );
    }
}

#[tokio::test]
async fn resolve_de_un_atajo_directo_que_falla_da_el_aviso_parejo() {
    let desktop = FakeDesktop::failing();
    let s = shortcuts(desktop.clone());
    let outcome = s.resolve("abrí el menú", "c1").await.unwrap();
    match outcome {
        ShortcutOutcome::Done(text) => assert_eq!(text, "No pude ejecutar ese atajo ahora."),
        ShortcutOutcome::Pending { .. } => panic!("no debería quedar pendiente"),
    }
    // Se intentó una vez; y no se devolvió None (que haría caer al modelo).
    assert_eq!(desktop.invoked().len(), 1);
}

#[tokio::test]
async fn resolve_de_un_atajo_con_confirmacion_no_ejecuta_hasta_confirmar() {
    let desktop = FakeDesktop::ok();
    let s = shortcuts(desktop.clone());
    let outcome = s
        .resolve("borrá mi tiempo de pantalla", "conv-9")
        .await
        .unwrap();
    let ShortcutOutcome::Pending { action, execute } = outcome else {
        panic!("clear_screen_time debe pedir confirmación");
    };
    assert_eq!(action.kind, "clear_screen_time");
    assert_eq!(action.conversation_id, "conv-9");
    assert_eq!(
        action.summary,
        "Voy a borrar el historial de tiempo de pantalla. ¿Lo confirmás?"
    );
    assert!(!action.id.is_empty());
    assert!(action.to.is_empty() && action.subject.is_empty() && action.body_preview.is_empty());
    // Todavía no se tocó el escritorio.
    assert!(desktop.invoked().is_empty());
    // Al ejecutar la acción confirmada, recién ahí se invoca.
    execute().await.unwrap();
    assert_eq!(desktop.invoked(), vec!["ClearScreenTime".to_owned()]);
}

#[tokio::test]
async fn la_accion_confirmada_propaga_el_error_del_escritorio() {
    let desktop = FakeDesktop::failing();
    let s = shortcuts(desktop.clone());
    let Some(ShortcutOutcome::Pending { execute, .. }) =
        s.resolve("borrar el tiempo de pantalla", "c1").await
    else {
        panic!("debe quedar pendiente");
    };
    assert!(execute().await.is_err());
    assert_eq!(desktop.invoked(), vec!["ClearScreenTime".to_owned()]);
}

#[tokio::test]
async fn cada_resolucion_pendiente_tiene_un_id_distinto() {
    let s = shortcuts(FakeDesktop::ok());
    let mut ids = Vec::new();
    for _ in 0..2 {
        let Some(ShortcutOutcome::Pending { action, .. }) =
            s.resolve("borrá mi tiempo de pantalla", "c1").await
        else {
            panic!("debe quedar pendiente");
        };
        ids.push(action.id);
    }
    assert_ne!(ids[0], ids[1]);
}

// ── 7. Frases extra ─────────────────────────────────────────────────────────────

fn extra(entries: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
    entries
        .iter()
        .map(|(key, phrases)| {
            (
                (*key).to_owned(),
                phrases.iter().map(|p| (*p).to_owned()).collect(),
            )
        })
        .collect()
}

#[test]
fn una_frase_extra_dispara_la_accion_indicada() {
    let s = Shortcuts::new(
        FakeDesktop::ok(),
        extra(&[("open_menu", &["Open the Menu!", "  mostrá el INICIO "])]),
    );
    assert_eq!(key_of(&s, "open the menu"), Some("open_menu"));
    assert_eq!(key_of(&s, "mostra el inicio"), Some("open_menu"));
    // Las de fábrica siguen.
    assert_eq!(key_of(&s, "abrí el menú"), Some("open_menu"));
}

#[test]
fn una_clave_desconocida_en_las_frases_extra_se_ignora() {
    let s = Shortcuts::new(
        FakeDesktop::ok(),
        extra(&[("format_disk", &["formatear todo"])]),
    );
    assert!(s.match_action("formatear todo").is_none());
}

#[test]
fn una_frase_extra_vacia_o_de_puro_signo_se_ignora() {
    let s = Shortcuts::new(
        FakeDesktop::ok(),
        extra(&[("open_menu", &["", "   ", "¿?"])]),
    );
    assert!(s.match_action("").is_none());
    assert!(s.match_action("¿?").is_none());
}

#[test]
fn una_frase_extra_no_le_roba_la_frase_a_otra_accion() {
    // «centro de control» es de fábrica de open_control_center: gana la de fábrica.
    let s = Shortcuts::new(
        FakeDesktop::ok(),
        extra(&[("open_menu", &["Centro de Control"])]),
    );
    assert_eq!(key_of(&s, "centro de control"), Some("open_control_center"));
}

#[test]
fn dos_acciones_que_reclaman_la_misma_frase_extra_resuelven_siempre_a_la_primera_del_catalogo() {
    // `pause_wallpaper` está antes que `resume_wallpaper` en el catálogo. Con un
    // `HashMap` el orden de iteración cambia entre instancias: se arman muchas
    // para que un recorrido no determinista asome.
    let position = |key: &str| CATALOG.iter().position(|(a, _)| a.key == key).unwrap();
    assert!(position("pause_wallpaper") < position("resume_wallpaper"));
    for _ in 0..64 {
        let s = Shortcuts::new(
            FakeDesktop::ok(),
            extra(&[
                ("resume_wallpaper", &["fondo"]),
                ("pause_wallpaper", &["fondo"]),
            ]),
        );
        assert_eq!(key_of(&s, "fondo"), Some("pause_wallpaper"));
    }
}

#[test]
fn una_frase_extra_repetida_no_repisa_la_de_fabrica_aunque_la_reclame_otra_accion() {
    // «pausar el fondo» es de fábrica de pause_wallpaper.
    let s = Shortcuts::new(
        FakeDesktop::ok(),
        extra(&[("resume_wallpaper", &["Pausar el fondo"])]),
    );
    assert_eq!(key_of(&s, "pausar el fondo"), Some("pause_wallpaper"));
}

#[tokio::test]
async fn una_frase_extra_de_un_atajo_con_confirmacion_tambien_confirma() {
    let desktop = FakeDesktop::ok();
    let s = Shortcuts::new(
        desktop.clone(),
        extra(&[("clear_screen_time", &["resetear pantalla"])]),
    );
    let outcome = s.resolve("resetear pantalla", "c1").await.unwrap();
    assert!(matches!(outcome, ShortcutOutcome::Pending { .. }));
    assert!(desktop.invoked().is_empty());
}

// ── Por omisión / sin escritorio ────────────────────────────────────────────────

#[tokio::test]
async fn el_escritorio_no_disponible_falla_cerrado() {
    assert!(UnavailableDesktop.invoke("OpenMenu").await.is_err());
}

#[tokio::test]
async fn la_capa_por_omision_empareja_pero_avisa_que_no_pudo_ejecutar() {
    let s = Shortcuts::default();
    assert_eq!(key_of(&s, "abrí el menú"), Some("open_menu"));
    let outcome = s.resolve("abrí el menú", "c1").await.unwrap();
    assert!(
        matches!(outcome, ShortcutOutcome::Done(text) if text == "No pude ejecutar ese atajo ahora.")
    );
}

// ── state_dir_from ──────────────────────────────────────────────────────────────

#[test]
fn state_directory_absoluto_se_usa_tal_cual() {
    let dir = state_dir_from(
        Some("/var/lib/lince".into()),
        Some(PathBuf::from("/home/ana/.local/state")),
    );
    assert_eq!(dir, Some(PathBuf::from("/var/lib/lince")));
}

#[test]
fn sin_state_directory_o_vacio_se_usa_la_base_xdg_con_la_subcarpeta() {
    let xdg = PathBuf::from("/home/ana/.local/state");
    let esperado = Some(xdg.join("vasak-assistant"));
    assert_eq!(state_dir_from(None, Some(xdg.clone())), esperado);
    assert_eq!(state_dir_from(Some("".into()), Some(xdg)), esperado);
}

#[test]
fn una_base_relativa_se_descarta() {
    assert_eq!(state_dir_from(Some("relativo/estado".into()), None), None);
    assert_eq!(
        state_dir_from(None, Some(PathBuf::from("relativo/state"))),
        None
    );
    // Un STATE_DIRECTORY relativo no cae a la base XDG: se descarta.
    assert_eq!(
        state_dir_from(
            Some("relativo".into()),
            Some(PathBuf::from("/home/ana/.local/state"))
        ),
        None
    );
}

#[test]
fn sin_state_directory_ni_xdg_no_hay_carpeta() {
    assert_eq!(state_dir_from(None, None), None);
    assert_eq!(state_dir_from(Some("".into()), None), None);
}

// ── extra_phrases_from ──────────────────────────────────────────────────────────

/// Un directorio temporal que se borra al soltarlo (`tempfile` no es dependencia
/// del crate: se arma a mano, como en las pruebas de diagnóstico).
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("vasak-shortcuts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, contents: &str) -> PathBuf {
        let path = self.0.join("shortcuts.json");
        std::fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn un_json_valido_de_frases_extra_se_parsea() {
    let dir = TempDir::new();
    let path = dir.file(r#"{"open_menu":["mostrá el inicio","open menu"]}"#);
    let extra = extra_phrases_from(&path);
    assert_eq!(extra.len(), 1);
    assert_eq!(
        extra["open_menu"],
        vec!["mostrá el inicio".to_owned(), "open menu".to_owned()]
    );
    // Lo leído, pasado a `Shortcuts::new`, agrega la frase.
    let s = Shortcuts::new(FakeDesktop::ok(), extra);
    assert_eq!(key_of(&s, "Open menu"), Some("open_menu"));
}

#[test]
fn un_archivo_de_frases_inexistente_da_un_mapa_vacio() {
    let dir = TempDir::new();
    assert!(extra_phrases_from(&dir.0.join("no-existe.json")).is_empty());
}

#[test]
fn un_json_invalido_o_de_otra_forma_da_un_mapa_vacio() {
    let dir = TempDir::new();
    assert!(extra_phrases_from(&dir.file("{no es json")).is_empty());
    assert!(extra_phrases_from(&dir.file(r#"{"open_menu":"no es lista"}"#)).is_empty());
    assert!(extra_phrases_from(&dir.file(r#"["x"]"#)).is_empty());
}

#[test]
fn una_ruta_ilegible_que_no_es_not_found_da_un_mapa_vacio() {
    // Un directorio en lugar de un archivo: la lectura falla con otro error.
    let dir = TempDir::new();
    assert!(extra_phrases_from(&dir.0).is_empty());
}
