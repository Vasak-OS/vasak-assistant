//! El token del login web (OAuth) de Anthropic, del lado del broker.
//!
//! En la variante «login web» ni el demonio ni la persona pasan una clave: el token
//! lo obtiene acá el broker corriendo `ant auth print-credentials --access-token`
//! —la CLI de Anthropic, que mantiene la sesión del login web y **refresca el token**
//! contra Anthropic cuando venció—. Como el broker es el único proceso con red, ese
//! refresco desatendido pasa solo, sin que el demonio ni la persona intervengan.
//!
//! El binario que se corre es `ant` del PATH. **Sólo para las pruebas** se puede
//! pisar con la variable de entorno `VASAK_ANT_BIN` (un `ant` de mentira que `qa`
//! inyecta); en producción la unidad no la define, así que se usa `ant`.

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

/// La variable que, **sólo en pruebas**, pisa el binario `ant`. En producción no se
/// define (la unidad la deja sin setear), así que se corre `ant` del PATH.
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

    /// El binario `ant` a correr: `VASAK_ANT_BIN` si está (sólo pruebas), o `ant` del
    /// PATH.
    fn bin() -> std::ffi::OsString {
        std::env::var_os(ANT_BIN_ENV)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "ant".into())
    }

    /// Corre `ant` y valida su stdout como un [`ApiKey`] (el mismo tipo y la misma
    /// validación que la clave del llavero: se reusa, no se inventa una nueva).
    /// `None` si el binario no está, si sale con código distinto de cero, si tarda de
    /// más o si el stdout no es un token válido.
    async fn fetch(&self) -> Option<ApiKey> {
        let run = Command::new(Self::bin())
            .args(["auth", "print-credentials", "--access-token"])
            .output();
        let output = match tokio::time::timeout(SPAWN_TIMEOUT, run).await {
            Ok(Ok(output)) => output,
            // Binario ausente, error de spawn o plazo agotado: sin token.
            Ok(Err(_)) | Err(_) => return None,
        };
        if !output.status.success() {
            return None;
        }
        ApiKey::parse(&output.stdout)
    }
}

impl TokenSource for AntTokenSource {
    fn access_token(&self) -> BoxFuture<'_, Option<ApiKey>> {
        Box::pin(async move {
            // Caché válida: se devuelve sin spawnear. El candado se suelta antes del
            // `fetch` (no se tiene tomado a través de un `.await` largo).
            {
                let cache = self.cache.lock().await;
                if let Some((at, token)) = cache.as_ref() {
                    if at.elapsed() < CACHE_TTL {
                        return Some(token.clone());
                    }
                }
            }
            let token = self.fetch().await?;
            *self.cache.lock().await = Some((Instant::now(), token.clone()));
            Some(token)
        })
    }
}

#[cfg(test)]
#[path = "token_tests.rs"]
mod tests;
