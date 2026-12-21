//! Pruebas de la fuente del token del login web: un `ant` de mentira (un script
//! de shell en una carpeta temporal) apuntado por `VASAK_ANT_BIN`. Nada toca la API
//! real de Anthropic ni el `ant` del sistema.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::*;

/// `VASAK_ANT_BIN` es del proceso entero y las pruebas corren en paralelo: quien
/// lo cambia toma este candado y lo suelta al terminar. Es de `tokio` porque se
/// sostiene a través de los `.await` de la prueba.
static ANT_LOCK: Mutex<()> = Mutex::const_new(());

/// Una carpeta temporal que se borra sola.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("vasak-ant-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// Un `ant` de mentira con ese cuerpo de shell; devuelve su ruta.
    fn fake_ant(&self, body: &str) -> PathBuf {
        let path = self.0.join("ant");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        // Sólo el dueño (quien corre la prueba lo ejecuta): evita los bits de
        // grupo/otros que marca SonarCloud (rust:S2612) sin perder nada.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn counter(&self) -> PathBuf {
        self.0.join("llamadas")
    }

    /// Cuántas veces se corrió el `ant` de mentira que cuenta (ver [`counting`]).
    fn calls(&self) -> usize {
        std::fs::read_to_string(self.counter())
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// El cuerpo de un `ant` que anota cada corrida en `counter` y da `token`.
fn counting(counter: &Path, token: &str) -> String {
    format!(
        "echo x >> '{}'\nprintf '%s\\n' '{token}'",
        counter.display()
    )
}

/// Apunta `VASAK_ANT_BIN` a `bin` mientras dure la prueba (con el candado tomado) y
/// lo devuelve a lo que era.
struct EnvGuard {
    old: Option<std::ffi::OsString>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

async fn use_ant(bin: &Path) -> EnvGuard {
    let lock = ANT_LOCK.lock().await;
    let old = std::env::var_os(ANT_BIN_ENV);
    std::env::set_var(ANT_BIN_ENV, bin);
    EnvGuard { old, _lock: lock }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.old.take() {
            Some(value) => std::env::set_var(ANT_BIN_ENV, value),
            None => std::env::remove_var(ANT_BIN_ENV),
        }
    }
}

#[tokio::test]
async fn con_un_ant_que_imprime_un_token_valido_se_devuelve_ese_token() {
    let scratch = Scratch::new();
    // También comprueba cómo se invoca: con otros argumentos, falla.
    let ant = scratch.fake_ant(
        r#"[ "$1 $2 $3" = "auth print-credentials --access-token" ] || exit 3
printf '%s\n' 'sk-ant-oat-prueba'"#,
    );
    let _env = use_ant(&ant).await;

    let token = AntTokenSource::new().access_token().await;

    assert_eq!(
        token.as_ref().map(ApiKey::expose),
        Some("sk-ant-oat-prueba")
    );
}

#[tokio::test]
async fn con_ant_ausente_no_hay_token() {
    let scratch = Scratch::new();
    let _env = use_ant(&scratch.0.join("no-existe")).await;

    assert!(AntTokenSource::new().access_token().await.is_none());
}

#[tokio::test]
async fn con_un_ant_que_sale_con_error_no_hay_token_aunque_haya_imprimido_algo() {
    let scratch = Scratch::new();
    let ant = scratch.fake_ant("printf '%s\\n' 'sk-ant-no-sirve'\nexit 1");
    let _env = use_ant(&ant).await;

    assert!(AntTokenSource::new().access_token().await.is_none());
}

#[tokio::test]
async fn con_un_ant_que_no_imprime_un_token_valido_no_hay_token() {
    let scratch = Scratch::new();
    for body in [
        "true",                        // nada
        "printf '   \\n'",             // sólo blancos
        "printf 'con\\001control\\n'", // caracteres de control
    ] {
        let ant = scratch.fake_ant(body);
        let _env = use_ant(&ant).await;
        assert!(
            AntTokenSource::new().access_token().await.is_none(),
            "{body:?} no es un token"
        );
    }
}

#[tokio::test]
async fn la_cache_evita_un_segundo_spawn_dentro_del_ttl() {
    let scratch = Scratch::new();
    let ant = scratch.fake_ant(&counting(&scratch.counter(), "sk-ant-cacheado"));
    let _env = use_ant(&ant).await;
    let source = AntTokenSource::new();

    let first = source.access_token().await;
    let second = source.access_token().await;
    let third = source.access_token().await;

    assert_eq!(first.as_ref().map(ApiKey::expose), Some("sk-ant-cacheado"));
    assert_eq!(first, second);
    assert_eq!(first, third);
    assert_eq!(scratch.calls(), 1, "ant se spawneó más de una vez");
}

#[tokio::test]
async fn un_fallo_no_se_guarda_en_la_cache() {
    let scratch = Scratch::new();
    // La primera corrida falla; la segunda anda.
    let ant = scratch.fake_ant(&format!(
        "if [ -e '{0}' ]; then printf '%s\\n' 'sk-ant-ya-anda'; else touch '{0}'; exit 1; fi",
        scratch.0.join("ya-corrio").display()
    ));
    let _env = use_ant(&ant).await;
    let source = AntTokenSource::new();

    assert!(source.access_token().await.is_none());
    assert_eq!(
        source.access_token().await.as_ref().map(ApiKey::expose),
        Some("sk-ant-ya-anda")
    );
}

#[tokio::test]
async fn el_token_no_aparece_en_el_debug() {
    let scratch = Scratch::new();
    let ant = scratch.fake_ant("printf '%s\\n' 'sk-ant-SECRETO-123'");
    let _env = use_ant(&ant).await;

    let token = AntTokenSource::new().access_token().await;

    let shown = format!("{token:?}");
    assert!(!shown.contains("SECRETO"), "{shown}");
}
