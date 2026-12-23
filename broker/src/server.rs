//! El servidor IPC: estado compartido, despacho de los pedidos y el bucle de
//! aceptación. Vive en la biblioteca (no en `main.rs`) para que tenga pruebas y
//! su cobertura se mida; `main.rs` sólo arma el socket y llama a [`run`].

use std::sync::Arc;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

use crate::anthropic::AnthropicBackend;
use crate::config::{provider_name, AuthMethod, BackendKind, Rejection, Selection, Settings};
use crate::keyring::RequestKey;
use crate::ollama::OllamaBackend;
use crate::openai::OpenAiBackend;
use crate::token::{AntTokenSource, TokenSource};
use vasak_assistant_ipc::{
    read_frame, write_frame, BackendError, BrokerEnvelope, BrokerRequest, BrokerResponse,
    ModelBackend,
};

/// Cuánto se espera el marco del pedido antes de cerrar la conexión. Acota al
/// cliente que abre, manda el largo y se calla: sin esto, su task (y hasta
/// `MAX_FRAME_BYTES`) quedarían colgadas. No cubre la llamada al modelo, que
/// puede tardar: envuelve sólo la lectura del sobre, no `handle`.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Cuánto se espera para escribir la respuesta antes de cerrar la conexión. Acota
/// al cliente que manda el pedido y después no lee: sin esto, la escritura (y el
/// permiso de conexión) quedarían colgados hasta que el otro lado leyera. No
/// cubre la llamada al modelo, que ya terminó cuando se escribe la respuesta.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Tope de conexiones a la vez. El cliente legítimo (el demonio) hace pocas; el
/// tope frena a un proceso del mismo usuario que intente abrir muchas de golpe.
const MAX_CONNECTIONS: usize = 32;

/// Lo que el broker decidió de la configuración al arrancar: el backend elegido
/// (con el permiso de remoto) o el rechazo, que se responde «no disponible».
pub enum Resolved {
    Ready {
        selection: Selection,
        allow_remote: bool,
    },
    Rejected(Rejection),
}

/// Lo que comparten todas las conexiones: el cliente HTTP (uno solo), lo que se
/// resolvió de la configuración del modelo y el allowlist de la habilidad web.
pub struct State {
    client: reqwest::Client,
    resolved: Resolved,
    /// Los hosts que la habilidad web puede leer (de `scope.json`). El broker es el
    /// dueño del destino web, igual que lo es del destino del modelo: la lista no
    /// viene en el pedido. Vacía, no sale nada ([`crate::web::host_allowed`]).
    web_allowed: Vec<String>,
    /// La fuente del token del login web (OAuth), una sola para todo el proceso: así
    /// su caché corta se comparte entre pedidos y no se spawnea `ant` en cada uno.
    /// Sólo se usa para Anthropic con `auth_method == Oauth`.
    tokens: Arc<dyn TokenSource>,
}

impl State {
    /// Arma el estado desde la configuración: elige el backend (y registra cuál)
    /// o guarda el rechazo para contestar «no disponible». El allowlist web sale de
    /// la misma config.
    pub fn from_settings(client: reqwest::Client, settings: &Settings) -> Self {
        let web_allowed = settings.web_allowed_hosts.clone();
        let resolved = match crate::config::select_backend(settings) {
            Ok(selection) => {
                let info = selection.info();
                info!(
                    backend = info.provider.as_str(),
                    host = info.host.as_str(),
                    local = info.local,
                    "backend elegido"
                );
                Resolved::Ready {
                    selection,
                    allow_remote: settings.allow_remote,
                }
            }
            Err(rejection) => {
                warn!(
                    backend = rejection.info.provider.as_str(),
                    "backend no disponible: {}", rejection.reason
                );
                Resolved::Rejected(rejection)
            }
        };
        Self {
            client,
            resolved,
            web_allowed,
            tokens: Arc::new(AntTokenSource::new()),
        }
    }

    /// Para las pruebas: arma el estado con un `Resolved` ya decidido y sin hosts
    /// web habilitados.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_resolved(client: reqwest::Client, resolved: Resolved) -> Self {
        Self {
            client,
            resolved,
            web_allowed: Vec::new(),
            tokens: Arc::new(AntTokenSource::new()),
        }
    }

    /// Para las pruebas: fija el allowlist web del estado.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_web_allowed(mut self, hosts: Vec<String>) -> Self {
        self.web_allowed = hosts;
        self
    }

    /// Para las pruebas: inyecta una fuente de token de mentira, sin spawnear `ant`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_token_source(mut self, tokens: Arc<dyn TokenSource>) -> Self {
        self.tokens = tokens;
        self
    }

    /// El backend para un pedido. Se arma por pedido porque la clave de OpenAI
    /// llega en el sobre; la dirección sale siempre de la configuración.
    ///
    /// `key_base_url` es la dirección que el demonio piensa usar (viaja siempre, con
    /// clave o sin ella). El broker la **compara** con la suya y sólo usa la clave si
    /// coinciden, para que —si la config cambió y reinició uno solo de los dos
    /// procesos— la clave del proveedor nuevo no viaje a la URL del viejo.
    /// [`handle`](Self::handle) ya rechaza el pedido entero cuando difieren (antes de
    /// llegar acá); esto queda como defensa en profundidad. El destino lo sigue
    /// decidiendo sólo la config del broker (`selection.url`); nunca se encamina por
    /// `key_base_url`.
    fn backend(
        &self,
        api_key: Option<String>,
        key_base_url: Option<String>,
    ) -> Option<Arc<dyn ModelBackend>> {
        let Resolved::Ready {
            selection,
            allow_remote,
        } = &self.resolved
        else {
            return None;
        };
        Some(match selection.kind {
            BackendKind::Ollama => Arc::new(OllamaBackend::new(
                self.client.clone(),
                selection.clone(),
                *allow_remote,
            )),
            BackendKind::OpenAi => {
                let key = match key_base_url {
                    Some(url) if url == selection.url.as_str() => api_key,
                    // Sin dirección, o para otra: la clave no se usa (pedido sin
                    // clave). No se manda nada hacia la URL de `key_base_url`.
                    _ => None,
                };
                Arc::new(OpenAiBackend::new(
                    self.client.clone(),
                    selection.clone(),
                    Arc::new(RequestKey::new(key)),
                ))
            }
            BackendKind::Anthropic => {
                // El método de autenticación lo decide la config PROPIA del broker
                // (`selection.auth_method`, de su `provider.json` protegido), NO el
                // sobre: `serve()` no autentica al peer del socket, así que un proceso
                // del usuario podría mandar `auth_method: oauth` y lograr que el broker
                // adjunte el token OAuth (credencial de la cuenta entera) a sus pedidos.
                // El campo del sobre queda sólo por compat de wire y se ignora acá.
                match selection.auth_method {
                    AuthMethod::Oauth => Arc::new(AnthropicBackend::new_oauth(
                        self.client.clone(),
                        selection.clone(),
                        self.tokens.clone(),
                    )),
                    AuthMethod::ApiKey => {
                        let key = match key_base_url {
                            Some(url) if url == selection.url.as_str() => api_key,
                            // Sin dirección, o para otra: la clave no se usa (pedido sin
                            // clave). No se manda nada hacia la URL de `key_base_url`.
                            _ => None,
                        };
                        Arc::new(AnthropicBackend::new(
                            self.client.clone(),
                            selection.clone(),
                            Arc::new(RequestKey::new(key)),
                        ))
                    }
                }
            }
        })
    }

    pub async fn handle(
        &self,
        request: BrokerRequest,
        api_key: Option<String>,
        key_base_url: Option<String>,
        provider: Option<String>,
        // El `auth_method` del sobre se recibe por compat de wire pero NO decide nada:
        // el método lo fija la config propia del broker (`selection.auth_method`), que
        // es la fuente confiable. Ver [`Self::backend`]. Se deja con `_` a propósito.
        _auth_method: Option<AuthMethod>,
    ) -> BrokerResponse {
        // La habilidad web no pasa por ningún `ModelBackend`: sale por el cliente
        // HTTP del broker con su propia defensa (allowlist + SSRF). Se atiende acá,
        // antes de `backend()`, para que no dependa de que la config del modelo sea
        // usable: se puede leer la web aunque el backend del modelo esté rechazado.
        if let BrokerRequest::WebFetch { url } = request {
            return BrokerResponse::Web(crate::web::fetch(&self.web_allowed, &url).await);
        }
        // La sesión del login web tampoco es un pedido de modelo: la sabe sólo el
        // broker (el único que corre `ant`), independiente de la config del modelo. Se
        // atiende acá, antes de `backend()` y de los chequeos de proveedor/dirección,
        // para que Configuración pueda consultarla aunque el backend del modelo esté
        // rechazado o apunte a otro proveedor. Sin sesión, sin `ant` o ante cualquier
        // error, `access_token()` da `None`: se responde `false` («no disponible, nunca
        // roto»).
        if let BrokerRequest::HasOauthSession = request {
            return BrokerResponse::OauthSession(self.tokens.access_token().await.is_some());
        }
        // Si el demonio resolvió un proveedor y no es el que sirve el broker, la
        // config cambió y se reinició uno solo de los dos procesos: se rechaza el
        // pedido en vez de mandarlo, para que la conversación no salga hacia el
        // destino del proveedor viejo. El destino lo decide la config del broker;
        // esto sólo compara identidad, igual que `key_base_url`, nunca encamina por
        // ella. Un demonio viejo no manda proveedor (`None`): no se chequea.
        if let Resolved::Ready { selection, .. } = &self.resolved {
            if let Some(wanted) = provider.as_deref() {
                let mine = provider_name(selection.kind);
                if wanted != mine {
                    let rejection = Rejection {
                        info: selection.info(),
                        reason: format!(
                            "el asistente quedó configurado con «{wanted}» pero el broker sigue sirviendo «{mine}»: reiniciá el servicio vasak-assistant-broker para que tome la configuración nueva."
                        ),
                    };
                    return rejected_response(&request, &rejection);
                }
            }
        }
        // Mismo proveedor pero otra dirección: el demonio piensa usar una URL distinta
        // de la que sirve el broker (se cambió la URL del mismo proveedor y se reinició
        // uno solo de los dos procesos). El chequeo de proveedor de arriba no lo ve,
        // porque el proveedor es el mismo. `key_base_url` viaja siempre —con clave o
        // sin ella, Ollama incluido—, así que esto rechaza el pedido entero antes de
        // mandar la conversación a la URL vieja, también cuando el backend no lleva
        // clave (`backend()` además retiene la clave como defensa en profundidad). Un
        // demonio viejo no manda `key_base_url` (`None`): no se chequea.
        if let Resolved::Ready { selection, .. } = &self.resolved {
            if let Some(url) = key_base_url.as_deref() {
                if url != selection.url.as_str() {
                    // El motivo cruza el IPC (D-Bus, estado) y el journal, así que
                    // sólo nombra el **origen** del broker, nunca la ruta: puede
                    // llevar datos privados (un id de cuenta en una pasarela), y las
                    // direcciones del broker van siempre recortadas a su origen (ver
                    // `crate::logging`). La dirección del demonio no se nombra. El
                    // chequeo de igualdad de arriba sí compara la URL entera, para
                    // detectar también un cambio de sólo la ruta.
                    let rejection = Rejection {
                        info: selection.info(),
                        reason: format!(
                            "el asistente quedó configurado con otra dirección, pero el broker sigue sirviendo «{}»: reiniciá el servicio vasak-assistant-broker para que tome la configuración nueva.",
                            crate::http::origin(&selection.url)
                        ),
                    };
                    return rejected_response(&request, &rejection);
                }
            }
        }
        match self.backend(api_key, key_base_url) {
            Some(backend) => dispatch(backend.as_ref(), request).await,
            None => {
                let Resolved::Rejected(rejection) = &self.resolved else {
                    unreachable!("sin backend sólo si la config se rechazó");
                };
                rejected_response(&request, rejection)
            }
        }
    }
}

/// Despacha el pedido al método del rasgo que le toca.
async fn dispatch(backend: &dyn ModelBackend, request: BrokerRequest) -> BrokerResponse {
    match request {
        BrokerRequest::Info => BrokerResponse::Info(backend.info()),
        BrokerRequest::Models => BrokerResponse::Models(backend.models().await),
        BrokerRequest::ActiveModel => BrokerResponse::ActiveModel(backend.active_model().await),
        BrokerRequest::SupportsTools => BrokerResponse::SupportsTools(backend.supports_tools()),
        BrokerRequest::ActiveSupportsTools => {
            BrokerResponse::Bool(backend.active_supports_tools().await)
        }
        BrokerRequest::Chat { messages } => BrokerResponse::Text(backend.chat(&messages).await),
        BrokerRequest::ChatLocalOnly { messages } => {
            BrokerResponse::Text(backend.chat_local_only(&messages).await)
        }
        BrokerRequest::ChatTools { messages, tools } => {
            BrokerResponse::Turn(backend.chat_tools(&messages, &tools).await)
        }
        BrokerRequest::ChatToolsLocalOnly { messages, tools } => {
            BrokerResponse::Turn(backend.chat_tools_local_only(&messages, &tools).await)
        }
        // `WebFetch` y `HasOauthSession` no son pedidos de modelo: `handle` los atiende
        // antes de llegar acá (no usan un `ModelBackend`).
        BrokerRequest::WebFetch { .. } => {
            unreachable!("WebFetch se atiende en handle, antes del despacho al modelo")
        }
        BrokerRequest::HasOauthSession => {
            unreachable!("HasOauthSession se atiende en handle, antes del despacho al modelo")
        }
    }
}

/// La respuesta cuando la configuración no se puede usar: «no disponible» con el
/// motivo, igual que el `RejectedBackend` del demonio. El demonio ya sirve este
/// caso de su lado; esto es la red de seguridad si igual llega un pedido.
fn rejected_response(request: &BrokerRequest, rejection: &Rejection) -> BrokerResponse {
    let unavailable = || BackendError::Unavailable(rejection.reason.clone());
    match request {
        BrokerRequest::Info => BrokerResponse::Info(rejection.info.clone()),
        BrokerRequest::Models => BrokerResponse::Models(Err(unavailable())),
        BrokerRequest::ActiveModel => BrokerResponse::ActiveModel(Err(unavailable())),
        BrokerRequest::SupportsTools => BrokerResponse::SupportsTools(false),
        BrokerRequest::ActiveSupportsTools => BrokerResponse::Bool(Err(unavailable())),
        BrokerRequest::Chat { .. } | BrokerRequest::ChatLocalOnly { .. } => {
            BrokerResponse::Text(Err(unavailable()))
        }
        BrokerRequest::ChatTools { .. } | BrokerRequest::ChatToolsLocalOnly { .. } => {
            BrokerResponse::Turn(Err(unavailable()))
        }
        // `WebFetch` y `HasOauthSession` no llegan acá (los atiende `handle` antes de
        // `backend()`); los brazos existen para el `match` exhaustivo. Si llegaran: web
        // «no disponible», y la sesión como no activa (`false`).
        BrokerRequest::WebFetch { .. } => BrokerResponse::Web(Err(unavailable())),
        BrokerRequest::HasOauthSession => BrokerResponse::OauthSession(false),
    }
}

/// Una conexión: un pedido y una respuesta. Un error de E/S acá es el demonio
/// cortando, o un sobre ilegible: la conexión se cierra sin más.
pub async fn serve(mut stream: UnixStream, state: &State) -> std::io::Result<()> {
    let envelope: BrokerEnvelope =
        match tokio::time::timeout(READ_TIMEOUT, read_frame(&mut stream)).await {
            Ok(result) => result?,
            // El cliente abrió y no mandó el marco a tiempo: se cierra sin dejar la
            // task colgada. La llamada al modelo, abajo, no tiene este plazo.
            Err(_elapsed) => return Ok(()),
        };
    let response = state
        .handle(
            envelope.request,
            envelope.api_key,
            envelope.key_base_url,
            envelope.provider,
            envelope.auth_method,
        )
        .await;
    // Un cliente que mandó el pedido y no lee la respuesta no retiene el permiso
    // de conexión: la escritura tiene su propio plazo, como la lectura de arriba.
    match tokio::time::timeout(WRITE_TIMEOUT, write_frame(&mut stream, &response)).await {
        Ok(result) => result,
        Err(_elapsed) => Ok(()),
    }
}

/// El bucle de aceptación: una task por conexión, acotada por [`MAX_CONNECTIONS`],
/// hasta un SIGTERM/SIGINT. El dueño del socket (su creación y su borrado) es
/// `main`.
pub async fn run(listener: UnixListener, state: Arc<State>) -> std::io::Result<()> {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        error!("no se pudo aceptar una conexión: {error}");
                        continue;
                    }
                };
                // Al tope, se descarta la conexión en vez de encolarla: así un
                // proceso del mismo usuario no acumula tasks ni fds.
                let Ok(permit) = limit.clone().try_acquire_owned() else {
                    debug!("demasiadas conexiones a la vez; se descarta una");
                    continue;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = serve(stream, &state).await {
                        debug!("la conexión del IPC terminó: {error}");
                    }
                });
            }
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "server_oauth_tests.rs"]
mod oauth_tests;
