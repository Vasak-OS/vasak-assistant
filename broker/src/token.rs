//! El token del login web (OAuth) de Anthropic, del lado del broker.
//!
//! En la variante «login web» ni el demonio ni la persona pasan una clave: el token
//! lo obtiene acá el broker corriendo `ant auth print-credentials --access-token`
//! —la CLI de Anthropic, que mantiene la sesión del login web y **refresca el token**
//! contra Anthropic cuando venció—. Como el broker es el único proceso con red, ese
//! refresco desatendido pasa solo, sin que el demonio ni la persona intervengan.
//!
//! `ant` se ejecuta por **ruta absoluta** (`/usr/bin/ant`, donde lo instala
//! `anthropic-cli-bin`), nunca resuelto por PATH: una app confinada podría plantar un
//! `ant` propio antes en el PATH de la sesión. Además el proceso se lanza con el
//! entorno **vaciado** (`env_clear`) y sólo se le pasa lo mínimo: una app confinada
//! puede plantar `~/.config/environment.d`, que el gestor de usuario inyecta en la
//! sesión (el mismo motivo por el que la unit borra `VASAK_CONFIG_PATH`), y de ahí
//! envenenar `PATH`, `ANTHROPIC_CONFIG_DIR` o `ANTHROPIC_BASE_URL` (redirigir el
//! refresco y exfiltrar el refresh token) o `ANTHROPIC_API_KEY`/`ANTHROPIC_AUTH_TOKEN`
//! (sustituir el token). Con el entorno vaciado nada de eso llega a `ant`.
//!
//! **Sólo en pruebas** (o con la bandera `test-support`) el binario se puede pisar con
//! `VASAK_ANT_BIN` (un `ant` de mentira que `qa` inyecta). En release esa variable ni
//! se lee.

use std::path::Path;
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::sync::Mutex;
use vasak_assistant_ipc::BoxFuture;

use crate::keyring::ApiKey;

/// Cuánto se espera a que `ant` imprima el token antes de darlo por no disponible.
/// Corto: `ant` lee un archivo local y, a lo sumo, hace un refresco HTTP.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Cuánto vale un token en caché antes de volver a preguntarle a `ant`. Corto: el
/// token de acceso dura bastante más, pero así se evita spawnear `ant` en cada
/// pedido y, a la vez, un refresco que `ant` haya hecho por su cuenta se toma pronto.
const CACHE_TTL: Duration = Duration::from_secs(60);

/// La ruta absoluta del binario `ant` en producción: donde lo instala el paquete
/// `anthropic-cli-bin` (`PKGBUILDS/anthropic-cli-bin`). Absoluta a propósito: no se
/// resuelve por PATH, que una app confinada podría torcer.
const ANT_BIN: &str = "/usr/bin/ant";

/// El subdirectorio de config de `ant` bajo el home: ahí guarda y rota el perfil
/// OAuth. Se le pasa explícito en `ANTHROPIC_CONFIG_DIR` y la unit abre justo esa
/// carpeta como escribible para que el refresco pueda persistir el token rotado.
const ANT_CONFIG_SUBDIR: &str = ".config/anthropic";

/// El `PATH` acotado con el que corre `ant`: sólo las rutas del sistema. No se hereda
/// el de la sesión (podría venir envenenado); a `ant`, estático, le alcanza para los
/// pocos binarios externos que pudiera invocar.
const SAFE_PATH: &str = "/usr/bin:/bin";

/// La variable que, **sólo en pruebas** (o con `test-support`), pisa el binario `ant`.
/// En release ni se lee.
#[cfg(any(test, feature = "test-support"))]
const ANT_BIN_ENV: &str = "VASAK_ANT_BIN";

/// De dónde sale el token para un pedido OAuth. Rasgo angosto para que el backend no
/// sepa de dónde viene (hoy de `ant`) y para que las pruebas pongan uno de mentira.
pub trait TokenSource: Send + Sync {
    /// El token de acceso, o `None` si no hay sesión de login web (no está `ant`, o
    /// no hay sesión iniciada). Nunca es un error duro: sin token el pedido va sin
    /// credencial y Anthropic contesta 401, que se informa como «no disponible».
    fn access_token(&self) -> BoxFuture<'_, Option<ApiKey>>;
}

/// El token desde `ant auth print-credentials --access-token`, con una caché corta
/// en memoria para no spawnear el proceso en cada pedido.
pub struct AntTokenSource {
    cache: Mutex<Option<(Instant, ApiKey)>>,
}

impl Default for AntTokenSource {
    fn default() -> Self {
        Self::new()
    }
}

impl AntTokenSource {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(None),
        }
    }

    /// El binario `ant` a correr: la ruta absoluta de producción. Sólo en pruebas (o
    /// con `test-support`) `VASAK_ANT_BIN` la pisa para inyectar un `ant` de mentira.
    fn bin() -> std::ffi::OsString {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(bin) = std::env::var_os(ANT_BIN_ENV).filter(|value| !value.is_empty()) {
            return bin;
        }
        ANT_BIN.into()
    }

    /// Corre `ant` con el entorno vaciado y sólo lo mínimo (PATH acotado, HOME y
    /// `ANTHROPIC_CONFIG_DIR` explícito), y valida su stdout como un [`ApiKey`] (el
    /// mismo tipo y la misma validación que la clave del llavero: se reusa, no se
    /// inventa una nueva). `None` si el binario no está, si sale con código distinto de
    /// cero, si tarda de más o si el stdout no es un token válido; cada caso se registra
    /// por categoría (nunca el stdout/stderr ni el token).
    async fn fetch(&self) -> Option<ApiKey> {
        let mut command = Command::new(Self::bin());
        command
            .args(["auth", "print-credentials", "--access-token"])
            // Entorno vaciado: nada de lo que una app confinada haya plantado en el
            // entorno de la sesión llega a `ant` (ver el encabezado del módulo).
            .env_clear()
            .env("PATH", SAFE_PATH)
            // Al vencer el timeout el future se dropea; sin esto `ant` quedaría vivo y
            // pedidos repetidos acumularían procesos contra `TasksMax` de la unit.
            .kill_on_drop(true);
        // HOME y el dir de config explícito, para que `ant` encuentre y rote su perfil
        // OAuth en la carpeta que la unit deja escribible. Sin HOME se corre igual
        // (`ant` usa su default): peor caso, no hay sesión y se devuelve `None`.
        if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
            command.env(
                "ANTHROPIC_CONFIG_DIR",
                Path::new(&home).join(ANT_CONFIG_SUBDIR),
            );
            command.env("HOME", home);
        }
        match tokio::time::timeout(SPAWN_TIMEOUT, command.output()).await {
            Ok(Ok(output)) if output.status.success() => ApiKey::parse(&output.stdout),
            Ok(Ok(output)) => {
                // Sólo el código de salida, nunca stdout/stderr: podrían traer datos.
                tracing::warn!(
                    code = output.status.code(),
                    "ant salió con error al pedir el token del login web"
                );
                None
            }
            Ok(Err(_)) => {
                tracing::warn!(
                    "no se pudo ejecutar ant para el token del login web (¿está instalado?)"
                );
                None
            }
            Err(_) => {
                tracing::warn!("ant no respondió a tiempo al pedir el token del login web");
                None
            }
        }
    }
}

impl TokenSource for AntTokenSource {
    fn access_token(&self) -> BoxFuture<'_, Option<ApiKey>> {
        Box::pin(async move {
            // Candado sostenido durante todo el `fetch` (single-flight): si la caché
            // venció y llegan varios pedidos a la vez, sólo uno corre `ant` —y rota el
            // refresh token una sola vez—; los demás esperan y toman el resultado. Con
            // `tokio::sync::Mutex` es correcto sostenerlo a través del `.await`, y el
            // timeout de 5 s acota la espera. Un fallo no se cachea: se reintenta al
            // siguiente pedido.
            let mut cache = self.cache.lock().await;
            if let Some((at, token)) = cache.as_ref() {
                if at.elapsed() < CACHE_TTL {
                    return Some(token.clone());
                }
            }
            let token = self.fetch().await?;
            *cache = Some((Instant::now(), token.clone()));
            Some(token)
        })
    }
}

#[cfg(test)]
#[path = "token_tests.rs"]
mod tests;
