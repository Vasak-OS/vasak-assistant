//! El andamiaje común de los backends HTTP de modelo (OpenAI y Anthropic).
//!
//! Los dos hablan `GET {base}/models` y un `POST` de chat sin streaming, con la
//! clave del llavero en cada pedido y las mismas defensas de [`crate::http`]
//! (tiempos, tope, sin redirecciones ni proxy). Lo único que cambia entre ellos
//! —el nombre para el registro, las cabeceras de autorización, la ruta y el
//! cuerpo del chat, y cómo se lee cada respuesta— lo aporta un [`Provider`]; todo
//! lo demás (envío, manejo de estado, lista de modelos, resolución del modelo y
//! la delegación del rasgo) vive acá una sola vez.

use std::sync::Arc;

use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use vasak_assistant_protocol::{Message, ModelInfo};

use vasak_assistant_ipc::{BackendError, BoxFuture, ChatMessage, ModelBackend, ModelTurn, ToolDef};

use crate::config::{AuthMethod, Selection};
use crate::http::{self, CHAT_TIMEOUT, LIST_TIMEOUT};
use crate::keyring::{ApiKey, RequestKey, SecretSource, ITEM_SERVICE};
use crate::token::TokenSource;

/// Tope de páginas al listar modelos: con la página máxima (1000) alcanza de
/// sobra para cualquier proveedor real; es sólo una red de seguridad contra un
/// servidor que devuelva `has_more` siempre `true`.
const MAX_MODEL_PAGES: usize = 50;

/// Tope de la lista de modelos **acumulada** (todas las páginas juntas), en bytes
/// de los ids. Cada página pasa el tope HTTP por separado, pero la respuesta
/// `Models` que vuelve por el IPC es una sola: sin este límite, varias páginas
/// podrían pasar [`vasak_assistant_ipc::MAX_FRAME_BYTES`] y `write_frame`
/// rechazaría el marco entero (el demonio lo vería como «no disponible» pese a una
/// respuesta buena). Se deja margen para el envoltorio JSON de la respuesta.
const MAX_MODELS_BYTES: usize = vasak_assistant_ipc::MAX_FRAME_BYTES - 1024;

/// El host oficial de la API de Anthropic. El token del login web (la credencial de
/// la cuenta entera) sólo se adjunta a este host o a un loopback (ver
/// [`HttpBackend::oauth_host_allowed`]).
const ANTHROPIC_HOST: &str = "api.anthropic.com";

/// Lo propio de cada proveedor HTTP: su nombre para el registro, cómo autoriza el
/// pedido, la ruta y el cuerpo del chat (con y sin herramientas) y cómo lee cada
/// respuesta. El resto lo pone [`HttpBackend`].
pub trait Provider: Default + Send + Sync + 'static {
    /// Nombre del backend para el registro (`backend = …`).
    fn name(&self) -> &'static str;

    /// La ruta del endpoint de chat relativa a la base (`chat/completions`,
    /// `messages`). Es también el nombre que va al registro de ese pedido.
    fn chat_endpoint(&self) -> &'static str;

    /// Le agrega al pedido las cabeceras de autorización. `credential` es la
    /// credencial ya expuesta (la clave del llavero con `ApiKey`, o el token del
    /// login web con `Oauth`), o `None` si no hay; marcarla como sensible para que no
    /// aparezca en ningún `Debug` es cosa del proveedor. `auth_method` dice con qué
    /// cabecera presentarla: sólo Anthropic la distingue (`x-api-key` vs
    /// `Authorization: Bearer`); los demás backends la ignoran.
    fn authorize(
        &self,
        request: RequestBuilder,
        credential: Option<&str>,
        auth_method: AuthMethod,
    ) -> RequestBuilder;

    /// El cuerpo del `POST` de chat sin herramientas.
    fn chat_body(&self, model: &str, messages: &[Message]) -> serde_json::Value;

    /// Lee la respuesta del chat sin herramientas: el texto.
    fn parse_chat(&self, body: &[u8]) -> Result<String, BackendError>;

    /// El cuerpo del `POST` de chat con herramientas.
    fn tools_body(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> serde_json::Value;

    /// Lee la respuesta del chat con herramientas: texto o llamadas.
    fn parse_chat_tools(&self, body: &[u8]) -> Result<ModelTurn, BackendError>;

    /// La ruta de la lista de modelos relativa a la base, con sus parámetros. Por
    /// omisión `models`; un proveedor que pagina (Anthropic) pide una página grande
    /// para traerlos todos de una.
    fn models_path(&self) -> &'static str {
        "models"
    }
}

/// Un backend de modelo que habla HTTP con un [`Provider`]. El cliente, la
/// selección y el llavero son comunes; el proveedor decide lo que cambia.
pub struct HttpBackend<P: Provider> {
    client: Client,
    selection: Selection,
    secrets: Arc<dyn SecretSource>,
    provider: P,
    /// Cómo autenticar los pedidos: con la clave del llavero (`ApiKey`, lo de
    /// siempre) o con el token del login web (`Oauth`, que da [`Self::tokens`]).
    auth_method: AuthMethod,
    /// La fuente del token del login web. Sólo se usa con `auth_method == Oauth`
    /// (sólo Anthropic); con `ApiKey` queda en `None`.
    tokens: Option<Arc<dyn TokenSource>>,
}

impl<P: Provider> HttpBackend<P> {
    /// Un backend que autentica con la clave del llavero (`x-api-key` /
    /// `Authorization: Bearer`), el camino de siempre.
    pub fn new(client: Client, selection: Selection, secrets: Arc<dyn SecretSource>) -> Self {
        Self {
            client,
            selection,
            secrets,
            provider: P::default(),
            auth_method: AuthMethod::ApiKey,
            tokens: None,
        }
    }

    /// Un backend que autentica con el token del login web (`Authorization: Bearer`,
    /// sólo Anthropic): el token sale de `tokens` (el broker, vía `ant`), no del
    /// llavero. No lleva clave; la fuente de secretos es una vacía.
    pub fn new_oauth(client: Client, selection: Selection, tokens: Arc<dyn TokenSource>) -> Self {
        Self {
            client,
            selection,
            secrets: Arc::new(RequestKey::new(None)),
            provider: P::default(),
            auth_method: AuthMethod::Oauth,
            tokens: Some(tokens),
        }
    }

    fn base(&self) -> &Url {
        &self.selection.url
    }

    /// La credencial para un pedido, según el método: la clave del llavero
    /// (`ApiKey`) o el token del login web que da el broker (`Oauth`). Las dos son
    /// un [`ApiKey`] ya validado; `None` si no hay.
    async fn credential(&self) -> Option<ApiKey> {
        match self.auth_method {
            AuthMethod::ApiKey => self.secrets.api_key(self.base().as_str()).await,
            AuthMethod::Oauth => {
                // Defensa en profundidad: el token del login web es la credencial de la
                // cuenta entera. Sólo se adjunta al host oficial de Anthropic o a un
                // loopback (la máquina misma); nunca a otro host remoto, aunque la
                // config (`provider.json`, ya protegida) apuntara a otro lado. Un
                // destino que no cumple va sin credencial → 401 → «no disponible», en
                // vez de llevarle el bearer a un tercero. Espeja el guard de
                // `key_base_url` de la rama de clave.
                if !self.oauth_host_allowed() {
                    tracing::warn!(
                        "no se adjunta el token del login web: la dirección del modelo no es la de Anthropic"
                    );
                    return None;
                }
                match &self.tokens {
                    Some(tokens) => tokens.access_token().await,
                    None => None,
                }
            }
        }
    }

    /// Si la dirección del modelo puede recibir el token del login web: sólo el host
    /// oficial de Anthropic. El login web es de Anthropic y no tiene otro destino
    /// legítimo —tampoco un loopback—, así que cualquier otro host no recibe el token
    /// (el pedido queda «no disponible»). Defensa en profundidad.
    fn oauth_host_allowed(&self) -> bool {
        self.base().host_str() == Some(ANTHROPIC_HOST)
    }

    /// `operation` es el nombre de lo que se pide (`models`, el endpoint de chat):
    /// es lo que va al registro, y no la ruta, que en una pasarela puede llevar un
    /// id de cuenta o un token. La credencial sale en cada pedido (ver
    /// [`Self::credential`]): con `ApiKey`, del llavero —así una clave nueva sirve sin
    /// reiniciar—; con `Oauth`, el token del broker. Si no hay, el pedido va sin
    /// autorización y un 401 se informa como «no disponible».
    async fn send(
        &self,
        request: RequestBuilder,
        operation: &'static str,
    ) -> Result<Response, BackendError> {
        let credential = self.credential().await;
        // En modo login web, sin token no hay a quién pedirle (falta `ant` o no hay
        // sesión): se devuelve «no disponible» con la guía de login en vez de mandar
        // el pedido sin autorización, que sólo volvería 401. En modo clave, en
        // cambio, un endpoint local sin clave sigue estando disponible, así que ahí
        // no se corta: se deja que el pedido salga.
        if self.auth_method == AuthMethod::Oauth && credential.is_none() {
            return Err(self.key_missing());
        }
        let response = self
            .provider
            .authorize(
                request,
                credential.as_ref().map(|credential| credential.expose()),
                self.auth_method,
            )
            .send()
            .await
            .map_err(|error| http::map_error(self.base(), error))?;
        tracing::debug!(
            backend = self.provider.name(),
            operation,
            status = response.status().as_u16(),
            "respuesta HTTP"
        );
        match response.status() {
            status if status.is_success() => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(self.key_missing()),
            // Sólo en el endpoint de chat un 404/410 es el modelo configurado
            // que el proveedor retiró; en `/models` un 404 es la URL mal, así
            // que ese caso sigue siendo `Failed` por la rama genérica.
            StatusCode::NOT_FOUND | StatusCode::GONE
                if operation == self.provider.chat_endpoint() =>
            {
                Err(self.model_gone())
            }
            status => Err(BackendError::Failed(format!(
                "{} respondió {status}",
                http::origin(self.base())
            ))),
        }
    }

    /// El proveedor contestó 404 o 410 al chat: no reconoce el modelo. Puede ser
    /// que lo haya retirado, o que la dirección base esté mal (p. ej. falta
    /// `/v1`); se dicen las dos causas sin perder lo accionable. Nombra NUESTRO
    /// modelo (dato propio), nunca el cuerpo del servidor, y sólo el origen: la
    /// ruta de una pasarela puede llevar un id de cuenta o un token, y este texto
    /// se registra.
    fn model_gone(&self) -> BackendError {
        match &self.selection.model {
            Some(model) => BackendError::Unavailable(format!(
                "El proveedor {} no reconoce el modelo «{model}»: puede que ya no esté disponible o que la dirección sea incorrecta. Elegí otro en Configuración → Asistente.",
                http::origin(self.base())
            )),
            None => BackendError::Unavailable(format!(
                "El proveedor {} no reconoce el modelo configurado: puede que ya no esté disponible o que la dirección sea incorrecta. Elegí otro en Configuración → Asistente.",
                http::origin(self.base())
            )),
        }
    }

    fn key_missing(&self) -> BackendError {
        // Sólo el origen: la ruta de una pasarela puede llevar un id de cuenta
        // o un token, y este texto se registra.
        match self.auth_method {
            // Login web: un 401/403 es que no hay sesión de `ant` (o el token no
            // sirve). No hay clave que guardar; se inicia sesión con `ant auth login`.
            AuthMethod::Oauth => BackendError::Unavailable(format!(
                "{} rechazó el acceso: no hay una sesión de login web válida. Iniciá sesión con «ant auth login».",
                http::origin(self.base()),
            )),
            AuthMethod::ApiKey => BackendError::Unavailable(format!(
                "{} pide una clave y en el llavero no hay ninguna válida para esa dirección: guardala desde Configuración → Asistente (llavero de {ITEM_SERVICE}).",
                http::origin(self.base()),
            )),
        }
    }

    /// La lista de modelos quedó cortada antes de terminar (`has_more` sin cursor,
    /// o se llegó al tope de páginas): se devuelve un error en vez de una lista
    /// incompleta que se vería como la lista entera.
    fn incomplete_models(&self) -> BackendError {
        BackendError::Failed(format!(
            "{} no terminó de listar los modelos: la lista quedaría incompleta",
            http::origin(self.base())
        ))
    }

    async fn list_models(&self) -> Result<Vec<String>, BackendError> {
        let mut ids = Vec::new();
        let mut bytes = 0usize;
        let mut after: Option<String> = None;
        // Se siguen las páginas con `after_id` hasta que `has_more` sea `false`
        // (Anthropic pagina; OpenAI manda todo en una). El tope de páginas es una
        // red de seguridad contra un servidor que devuelva `has_more` siempre
        // `true`; el de bytes, contra una lista que no entre en un marco IPC.
        for _ in 0..MAX_MODEL_PAGES {
            let mut url = http::endpoint(self.base(), self.provider.models_path())?;
            if let Some(cursor) = &after {
                // `append_pair` codifica el cursor: no se arma la query a mano.
                url.query_pairs_mut().append_pair("after_id", cursor);
            }
            let response = self
                .send(self.client.get(url).timeout(LIST_TIMEOUT), "models")
                .await?;
            let page = parse_models_response(&http::read_capped(self.base(), response).await?)?;
            for model in page.data {
                // El tamaño del id YA serializado a JSON (comillas y escapes
                // incluidos) más la coma: un id con barras o comillas ocupa más que
                // su largo decodificado. `to_string` de un String no falla; el
                // fallback sólo existe para no entrar en pánico nunca.
                let encoded = serde_json::to_string(&model.id)
                    .map(|json| json.len())
                    .unwrap_or(model.id.len() * 2 + 2);
                bytes = bytes.saturating_add(encoded + 1);
                if bytes > MAX_MODELS_BYTES {
                    return Err(BackendError::Failed(format!(
                        "{} devolvió una lista de modelos demasiado grande para el puente",
                        http::origin(self.base())
                    )));
                }
                ids.push(model.id);
            }
            if !page.has_more {
                return Ok(ids);
            }
            match page.last_id {
                Some(cursor) => after = Some(cursor),
                // `has_more` sin cursor: el servidor dice que faltan páginas pero no
                // da con qué pedirlas; la lista quedaría incompleta.
                None => return Err(self.incomplete_models()),
            }
        }
        // Se agotó el tope de páginas y la última dijo `has_more`: incompleta.
        Err(self.incomplete_models())
    }

    /// El modelo configurado tal cual (un proveedor no siempre lista todos los
    /// que acepta), o el primero de la lista si no hay. Un remoto sin modelo ya
    /// lo rechazó `config::select_backend`.
    async fn resolve_model(&self) -> Result<String, BackendError> {
        if let Some(model) = &self.selection.model {
            return Ok(model.clone());
        }
        self.list_models().await?.into_iter().next().ok_or_else(|| {
            BackendError::Unavailable(format!(
                "{} no ofrece ningún modelo.",
                http::origin(self.base())
            ))
        })
    }

    async fn send_chat(&self, messages: &[Message]) -> Result<String, BackendError> {
        let model = self.resolve_model().await?;
        let request = self
            .client
            .post(http::endpoint(self.base(), self.provider.chat_endpoint())?)
            .timeout(CHAT_TIMEOUT)
            .json(&self.provider.chat_body(&model, messages));
        let response = self.send(request, self.provider.chat_endpoint()).await?;
        self.provider
            .parse_chat(&http::read_capped(self.base(), response).await?)
    }

    async fn send_chat_tools(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<ModelTurn, BackendError> {
        let model = self.resolve_model().await?;
        let request = self
            .client
            .post(http::endpoint(self.base(), self.provider.chat_endpoint())?)
            .timeout(CHAT_TIMEOUT)
            .json(&self.provider.tools_body(&model, messages, tools));
        let response = self.send(request, self.provider.chat_endpoint()).await?;
        self.provider
            .parse_chat_tools(&http::read_capped(self.base(), response).await?)
    }
}

impl<P: Provider> ModelBackend for HttpBackend<P> {
    fn info(&self) -> ModelInfo {
        self.selection.info()
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<String>, BackendError>> {
        Box::pin(self.list_models())
    }

    /// Pregunta la lista aunque el modelo esté configurado: es lo que dice si
    /// el servidor responde y si acepta la clave.
    fn active_model(&self) -> BoxFuture<'_, Result<ModelInfo, BackendError>> {
        Box::pin(async move {
            let listed = self.list_models().await?;
            let name = match &self.selection.model {
                Some(model) => model.clone(),
                None => listed.into_iter().next().ok_or_else(|| {
                    BackendError::Unavailable(format!(
                        "{} no ofrece ningún modelo.",
                        http::origin(self.base())
                    ))
                })?,
            };
            Ok(ModelInfo {
                name,
                ..self.info()
            })
        })
    }

    fn chat<'a>(&'a self, messages: &'a [Message]) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(self.send_chat(messages))
    }

    fn supports_tools(&self) -> bool {
        // Tanto la API de OpenAI como la Messages API de Anthropic aceptan `tools`
        // siempre. No hay un endpoint estándar para saber si el modelo concreto
        // las admite: se le ofrecen igual, y si no sabe usarlas responde texto —o,
        // si las rechaza, el pedido queda «no disponible», nunca roto (decisión 2).
        true
    }

    fn chat_tools<'a>(
        &'a self,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDef],
    ) -> BoxFuture<'a, Result<ModelTurn, BackendError>> {
        Box::pin(self.send_chat_tools(messages, tools))
    }
}

/// La lista de modelos: los dos proveedores devuelven `{"data":[{"id":…}]}`.
#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<ModelEntry>,
    /// Anthropic pagina: `has_more` dice si faltan páginas y `last_id` es el cursor
    /// para la siguiente (`after_id`). OpenAI no los manda: `has_more` queda en
    /// `false` y la lista sale en una sola página.
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

fn parse_models_response(body: &[u8]) -> Result<ModelsResponse, BackendError> {
    serde_json::from_slice::<ModelsResponse>(body)
        .map_err(|_| BackendError::Failed("lista de modelos ilegible".into()))
}

/// La respuesta de `/models`: los ids de los modelos (de una sola página).
pub fn parse_models(body: &[u8]) -> Result<Vec<String>, BackendError> {
    Ok(parse_models_response(body)?
        .data
        .into_iter()
        .map(|model| model.id)
        .collect())
}

/// Los escenarios comunes a todos los backends HTTP, una sola vez: se ejercitan
/// a través de [`crate::openai::OpenAiBackend`], porque el andamiaje es el mismo
/// para cualquier [`Provider`]. Lo propio de cada proveedor (cabeceras, cuerpos,
/// parsers) se prueba en su módulo.
#[cfg(test)]
mod tests {
    /// El tope del contrato, escrito a mano: si alguien lo sube, estas pruebas lo notan.
    const TOPE: usize = 256 * 1024;

    use super::*;
    use crate::openai::OpenAiBackend;
    use crate::test_support::{
        api_server, client, closed_port_url, local_selection, search_tool, user_message,
        user_thread, FakeServer, FixedKey, Reply,
    };

    const MODELS: &str = r#"{"data":[{"id":"modelo-a"},{"id":"modelo-b"}]}"#;
    const COMPLETION: &str = r#"{"choices":[{"message":{"content":"Hola, soy Lince."}}]}"#;

    fn backend(server: &FakeServer, model: Option<&str>, key: Option<&str>) -> OpenAiBackend {
        OpenAiBackend::new(
            client(),
            local_selection("openai", &server.url("/v1"), model),
            FixedKey::new(key),
        )
    }

    async fn server(chat: impl Fn() -> Reply + Send + Sync + 'static) -> FakeServer {
        api_server("/v1/chat/completions", MODELS, chat).await
    }

    #[test]
    fn parse_models_lee_los_ids_y_rechaza_lo_ilegible() {
        assert_eq!(
            parse_models(MODELS.as_bytes()).unwrap(),
            ["modelo-a", "modelo-b"]
        );
        assert!(matches!(parse_models(b"[]"), Err(BackendError::Failed(_))));
    }

    #[test]
    fn el_error_de_la_lista_no_repite_lo_que_mando_el_servidor() {
        assert_eq!(
            parse_models(br#"{"data":"SECRETO-DEL-SERVIDOR"}"#).unwrap_err(),
            BackendError::Failed("lista de modelos ilegible".into())
        );
    }

    #[tokio::test]
    async fn models_lista_los_ids_del_servidor() {
        let server = server(|| Reply::json(COMPLETION)).await;
        let backend = backend(&server, None, None);
        assert_eq!(backend.models().await.unwrap(), ["modelo-a", "modelo-b"]);
        assert_eq!(server.captured()[0].path, "/v1/models");
        assert_eq!(server.captured()[0].method, "GET");
    }

    #[tokio::test]
    async fn sin_modelo_configurado_el_chat_usa_el_primero_de_la_lista() {
        let server = server(|| Reply::json(COMPLETION)).await;
        backend(&server, None, None)
            .chat(&[user_message("hola")])
            .await
            .unwrap();
        let chat = server
            .captured()
            .into_iter()
            .find(|p| p.method == "POST")
            .unwrap();
        assert_eq!(chat.json()["model"], "modelo-a");
    }

    #[tokio::test]
    async fn con_modelo_configurado_el_chat_no_pide_la_lista() {
        let server = server(|| Reply::json(COMPLETION)).await;
        backend(&server, Some("fijo"), None)
            .chat(&[user_message("hola")])
            .await
            .unwrap();
        assert_eq!(server.captured().len(), 1);
        assert_eq!(server.captured()[0].json()["model"], "fijo");
    }

    #[tokio::test]
    async fn active_model_pregunta_la_lista_aunque_haya_modelo_configurado() {
        let server = server(|| Reply::json(COMPLETION)).await;
        let active = backend(&server, Some("otro"), None)
            .active_model()
            .await
            .unwrap();
        assert_eq!(active.name, "otro");
        assert_eq!(active.provider, "openai");
        assert_eq!(server.captured().len(), 1);
    }

    #[tokio::test]
    async fn active_model_sin_configurar_trae_el_primero_y_sin_ninguno_da_no_disponible() {
        let server = server(|| Reply::json(COMPLETION)).await;
        assert_eq!(
            backend(&server, None, None)
                .active_model()
                .await
                .unwrap()
                .name,
            "modelo-a"
        );

        let vacio = FakeServer::start(|_| Reply::json(r#"{"data":[]}"#)).await;
        let sin_modelos = backend(&vacio, None, None);
        for result in [
            sin_modelos.active_model().await.map(drop),
            sin_modelos.chat(&[user_message("hola")]).await.map(drop),
        ] {
            match result {
                Err(BackendError::Unavailable(text)) => assert!(text.contains("ningún modelo")),
                other => panic!("se esperaba Unavailable, dio {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn un_401_o_un_403_dan_no_disponible_con_el_motivo_y_sin_la_clave() {
        for status in [401, 403] {
            let server = FakeServer::start(move |_| Reply::status(status)).await;
            let backend = backend(&server, Some("m"), Some("sk-prueba"));
            for result in [
                backend.chat(&[user_message("hola")]).await.map(drop),
                backend.models().await.map(drop),
                backend.active_model().await.map(drop),
            ] {
                match result {
                    Err(BackendError::Unavailable(text)) => {
                        assert!(text.contains("pide una clave"), "{status}: {text}");
                        assert!(text.contains(ITEM_SERVICE));
                        assert!(!text.contains("sk-prueba"));
                    }
                    other => panic!("{status}: se esperaba Unavailable, dio {other:?}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn un_401_o_un_403_en_chat_tools_dan_no_disponible_sin_la_clave() {
        for status in [401, 403] {
            let server = FakeServer::start(move |_| Reply::status(status)).await;
            let backend = backend(&server, Some("m"), Some("sk-prueba"));
            match backend.chat_tools(&user_thread(), &[search_tool()]).await {
                Err(BackendError::Unavailable(text)) => {
                    assert!(text.contains("pide una clave"), "{status}: {text}");
                    assert!(!text.contains("sk-prueba"));
                }
                other => panic!("{status}: se esperaba Unavailable, dio {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn otro_estado_de_error_da_fallo_con_el_estado() {
        let server = server(|| Reply::status(500)).await;
        match backend(&server, Some("m"), None)
            .chat(&[user_message("hola")])
            .await
        {
            Err(BackendError::Failed(text)) => assert!(text.contains("500")),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn un_404_o_un_410_en_el_chat_dan_no_disponible_con_el_modelo() {
        for status in [404, 410] {
            let server = FakeServer::start(move |_| Reply::status(status)).await;
            let backend = backend(&server, Some("meta/llama-3.1-8b-instruct"), None);
            match backend.chat(&[user_message("hola")]).await {
                Err(BackendError::Unavailable(text)) => {
                    assert!(
                        text.contains("meta/llama-3.1-8b-instruct"),
                        "{status}: {text}"
                    );
                    assert!(text.contains("Configuración"), "{status}: {text}");
                }
                other => panic!("{status}: se esperaba Unavailable, dio {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn un_404_o_un_410_en_chat_tools_dan_no_disponible_con_el_modelo() {
        for status in [404, 410] {
            let server = FakeServer::start(move |_| Reply::status(status)).await;
            let backend = backend(&server, Some("meta/llama-3.1-8b-instruct"), None);
            match backend.chat_tools(&user_thread(), &[search_tool()]).await {
                Err(BackendError::Unavailable(text)) => {
                    assert!(
                        text.contains("meta/llama-3.1-8b-instruct"),
                        "{status}: {text}"
                    );
                    assert!(text.contains("Configuración"), "{status}: {text}");
                }
                other => panic!("{status}: se esperaba Unavailable, dio {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn el_aviso_de_modelo_retirado_no_filtra_el_cuerpo_del_servidor() {
        let server = FakeServer::start(|_| Reply::new(410, "SECRETO-DEL-SERVIDOR")).await;
        match backend(&server, Some("m"), None)
            .chat(&[user_message("hola")])
            .await
        {
            Err(BackendError::Unavailable(text)) => {
                assert!(!text.contains("SECRETO-DEL-SERVIDOR"), "{text}");
            }
            other => panic!("se esperaba Unavailable, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn sin_modelo_configurado_un_410_en_el_chat_da_no_disponible_sin_nombre_de_modelo() {
        let server = server(|| Reply::status(410)).await;
        match backend(&server, None, None)
            .chat(&[user_message("hola")])
            .await
        {
            Err(BackendError::Unavailable(text)) => {
                assert!(text.contains("Configuración"), "{text}");
                let base = Url::parse(&server.url("/v1")).unwrap();
                assert!(text.contains(&http::origin(&base)), "{text}");
                assert!(!text.contains('«'), "{text}");
                assert!(!text.contains("modelo-a"), "{text}");
            }
            other => panic!("se esperaba Unavailable, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn un_404_en_el_listado_de_modelos_sigue_siendo_fallo_con_el_estado() {
        let server = FakeServer::start(|_| Reply::status(404)).await;
        match backend(&server, Some("m"), None).models().await {
            Err(BackendError::Failed(text)) => assert!(text.contains("404"), "{text}"),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn una_respuesta_con_json_invalido_da_fallo() {
        let server = server(|| Reply::json("<html>no es json</html>")).await;
        match backend(&server, Some("m"), None)
            .chat(&[user_message("hola")])
            .await
        {
            Err(BackendError::Failed(text)) => assert!(text.contains("ilegible")),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn un_cuerpo_de_mas_de_256_kib_se_corta() {
        let enorme = "a".repeat(TOPE + 1);
        let server = server(move || Reply::json(&enorme)).await;
        match backend(&server, Some("m"), None)
            .chat(&[user_message("hola")])
            .await
        {
            Err(BackendError::Failed(text)) => assert!(text.contains("tope")),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn una_redireccion_no_se_sigue_y_la_clave_no_llega_al_otro_servidor() {
        let destino = FakeServer::start(|_| Reply::json(MODELS)).await;
        let url = destino.url("/robado");
        let origen = FakeServer::start(move |_| Reply::redirect(&url)).await;

        let result = backend(&origen, Some("m"), Some("sk-prueba"))
            .chat(&[user_message("hola")])
            .await;

        assert!(matches!(result, Err(BackendError::Failed(_))), "{result:?}");
        assert_eq!(origen.captured().len(), 1);
        assert!(destino.captured().is_empty());
    }

    #[tokio::test]
    async fn sin_servidor_da_no_disponible_con_la_direccion() {
        let url = closed_port_url();
        let backend = OpenAiBackend::new(
            client(),
            local_selection("openai", &format!("{url}v1"), Some("m")),
            FixedKey::new(None),
        );
        match backend.chat(&[user_message("hola")]).await {
            Err(BackendError::Unavailable(text)) => assert!(text.contains("no responde")),
            other => panic!("se esperaba Unavailable, dio {other:?}"),
        }
    }

    #[test]
    fn el_backend_declara_soporte_de_herramientas() {
        let selection = local_selection("openai", "http://127.0.0.1:8080/v1", None);
        assert!(OpenAiBackend::new(client(), selection, FixedKey::new(None)).supports_tools());
    }
}
