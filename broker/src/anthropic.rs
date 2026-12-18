//! El backend nativo de Anthropic (Claude).
//!
//! `GET {base}/models` y `POST {base}/messages` sin streaming, la Messages API
//! propia de Anthropic. A diferencia del backend de OpenAI: la clave va en la
//! cabecera `x-api-key` (no `Authorization`), siempre acompañada de
//! `anthropic-version`; el `system` es un campo aparte, no un mensaje con rol; y
//! `max_tokens` es obligatorio. Las herramientas son las nativas (`tool_use` /
//! `tool_result`). Las defensas comunes —tiempos, tope, sin redirecciones ni
//! proxy— están en [`crate::http`].
//!
//! La clave sale del llavero en cada pedido ([`crate::keyring`]), así una clave
//! nueva sirve sin reiniciar. Si no hay, el pedido va sin `x-api-key`: Anthropic
//! contesta 401, que se informa como «no disponible» con el motivo.

use std::sync::Arc;

use reqwest::header::HeaderValue;
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use serde_json::json;
use vasak_assistant_protocol::{Message, ModelInfo, Role};

use vasak_assistant_ipc::{
    BackendError, BoxFuture, ChatMessage, ModelBackend, ModelTurn, ToolCall, ToolDef,
};

use crate::config::Selection;
use crate::http::{self, CHAT_TIMEOUT, LIST_TIMEOUT};
use crate::keyring::{SecretSource, ITEM_SERVICE};

/// La versión de la API que se declara en cada pedido. Anthropic la exige; esta
/// es la estable que sirve para chat y herramientas.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic exige `max_tokens`. Alcanza para una respuesta del asistente, y el
/// cuerpo igual se corta en `MAX_RESPONSE_BYTES` ([`crate::http::read_capped`]).
const MAX_TOKENS: u32 = 4096;

pub struct AnthropicBackend {
    client: Client,
    selection: Selection,
    secrets: Arc<dyn SecretSource>,
}

impl AnthropicBackend {
    pub fn new(client: Client, selection: Selection, secrets: Arc<dyn SecretSource>) -> Self {
        Self {
            client,
            selection,
            secrets,
        }
    }

    fn base(&self) -> &Url {
        &self.selection.url
    }

    /// Le pone la versión (siempre) y la clave (si hay) al pedido. La clave va
    /// marcada como sensible: no aparece en ningún `Debug`.
    async fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        let request = request.header("anthropic-version", ANTHROPIC_VERSION);
        match self.secrets.api_key(self.base().as_str()).await {
            Some(key) => match HeaderValue::from_str(key.expose()) {
                Ok(mut value) => {
                    value.set_sensitive(true);
                    request.header("x-api-key", value)
                }
                // Una clave con bytes que no van en una cabecera: se manda sin
                // ella (Anthropic contesta 401, «no disponible» con el motivo).
                Err(_) => request,
            },
            None => request,
        }
    }

    /// `operation` es el nombre de lo que se pide (`models`, `messages`): es lo
    /// que va al registro, y no la ruta, que en una pasarela puede llevar un id
    /// de cuenta o un token.
    async fn send(
        &self,
        request: RequestBuilder,
        operation: &'static str,
    ) -> Result<Response, BackendError> {
        let response = self
            .authorize(request)
            .await
            .send()
            .await
            .map_err(|error| http::map_error(self.base(), error))?;
        tracing::debug!(
            backend = "anthropic",
            operation,
            status = response.status().as_u16(),
            "respuesta HTTP"
        );
        match response.status() {
            status if status.is_success() => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(self.key_missing()),
            status => Err(BackendError::Failed(format!(
                "{} respondió {status}",
                http::origin(self.base())
            ))),
        }
    }

    fn key_missing(&self) -> BackendError {
        // Sólo el origen: la ruta de una pasarela puede llevar un id de cuenta
        // o un token, y este texto se registra.
        BackendError::Unavailable(format!(
            "{} pide una clave y en el llavero no hay ninguna válida para esa dirección: guardala desde Configuración → Asistente (llavero de {ITEM_SERVICE}).",
            http::origin(self.base()),
        ))
    }

    async fn list_models(&self) -> Result<Vec<String>, BackendError> {
        let request = self
            .client
            .get(http::endpoint(self.base(), "models")?)
            .timeout(LIST_TIMEOUT);
        let response = self.send(request, "models").await?;
        parse_models(&http::read_capped(self.base(), response).await?)
    }

    /// El modelo configurado tal cual, o el primero de la lista si no hay. Un
    /// remoto sin modelo ya lo rechazó `config::select_backend`.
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
        let (system, turns) = split_messages(messages);
        let request = self
            .client
            .post(http::endpoint(self.base(), "messages")?)
            .timeout(CHAT_TIMEOUT)
            .json(&chat_body(&model, system, turns, None));
        let response = self.send(request, "messages").await?;
        parse_chat(&http::read_capped(self.base(), response).await?)
    }

    /// Un turno con herramientas: igual que [`Self::send_chat`] pero manda las
    /// `tools` y lee los bloques `tool_use`. La dirección y el modelo son fijos,
    /// así que la localidad la decide el rasgo (`chat_tools_local_only` sobre
    /// [`Self::info`]), no este método.
    async fn send_chat_tools(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<ModelTurn, BackendError> {
        let model = self.resolve_model().await?;
        let (system, turns) = split_chat_messages(messages);
        let tools = tools.iter().map(tool_spec).collect::<Vec<_>>();
        let request = self
            .client
            .post(http::endpoint(self.base(), "messages")?)
            .timeout(CHAT_TIMEOUT)
            .json(&chat_body(&model, system, turns, Some(tools)));
        let response = self.send(request, "messages").await?;
        parse_chat_tools(&http::read_capped(self.base(), response).await?)
    }
}

impl ModelBackend for AnthropicBackend {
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
        // La Messages API de Anthropic acepta `tools` siempre. No hay un endpoint
        // estándar para saber si el modelo concreto las admite: se le ofrecen
        // igual, y si no las usa responde texto (nunca roto, decisión 2).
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

// ── Lo que va ─────────────────────────────────────────────────────────────────

/// El cuerpo de `/messages`: el modelo, el tope obligatorio, la conversación, el
/// `system` aparte (si hay) y las herramientas (si hay). `stream` apagado.
fn chat_body(
    model: &str,
    system: Option<String>,
    messages: Vec<serde_json::Value>,
    tools: Option<Vec<serde_json::Value>>,
) -> serde_json::Value {
    let mut body = json!({
        "model": model,
        "max_tokens": MAX_TOKENS,
        "messages": messages,
        "stream": false,
    });
    if let Some(system) = system {
        body["system"] = json!(system);
    }
    if let Some(tools) = tools {
        body["tools"] = json!(tools);
    }
    body
}

/// Una herramienta en el formato de Anthropic: nombre, descripción y el esquema
/// JSON de los argumentos en `input_schema` (no `parameters`, como OpenAI).
fn tool_spec(tool: &ToolDef) -> serde_json::Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.parameters,
    })
}

/// Separa el hilo de [`Message`] en el `system` (todos los turnos de sistema,
/// unidos) y los mensajes `user`/`assistant`: Anthropic no admite el rol
/// `system` entre los mensajes, va en su propio campo.
fn split_messages(messages: &[Message]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut system = Vec::new();
    let mut turns = Vec::new();
    for message in messages {
        match message.role {
            Role::System => system.push(message.content.clone()),
            Role::User => turns.push(json!({"role": "user", "content": message.content})),
            Role::Assistant => turns.push(json!({"role": "assistant", "content": message.content})),
        }
    }
    (join_system(system), turns)
}

/// Como [`split_messages`] pero sobre [`ChatMessage`]: el asistente puede llevar
/// llamadas (`tool_use`) y el resultado de una herramienta entra como un turno
/// del usuario con un bloque `tool_result` apareado por `tool_use_id`.
fn split_chat_messages(messages: &[ChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut system = Vec::new();
    let mut turns = Vec::new();
    for message in messages {
        match message {
            ChatMessage::System(content) => system.push(content.clone()),
            ChatMessage::User(content) => turns.push(json!({"role": "user", "content": content})),
            ChatMessage::Assistant { text, calls } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                for call in calls {
                    content.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": call.arguments,
                    }));
                }
                turns.push(json!({"role": "assistant", "content": content}));
            }
            ChatMessage::Tool { id, content } => turns.push(json!({
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": id, "content": content}],
            })),
        }
    }
    (join_system(system), turns)
}

fn join_system(system: Vec<String>) -> Option<String> {
    (!system.is_empty()).then(|| system.join("\n\n"))
}

// ── Lo que viene ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct MessagesResponse {
    content: Vec<ContentBlock>,
}

/// Un bloque de la respuesta. `Other` traga los que no interesan (por ejemplo
/// `thinking`) para no romper ante un tipo nuevo.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

/// La respuesta de `/messages` sin herramientas: el texto de todos los bloques
/// de texto, unidos.
pub fn parse_chat(body: &[u8]) -> Result<String, BackendError> {
    let response = serde_json::from_slice::<MessagesResponse>(body)
        .map_err(|_| BackendError::Failed("respuesta del modelo ilegible".into()))?;
    let text = response
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    if text.is_empty() {
        return Err(BackendError::Failed("el modelo respondió sin texto".into()));
    }
    Ok(text)
}

/// La respuesta de `/messages` con herramientas: si hay bloques `tool_use`, las
/// llamadas que pidió el modelo; si no, el texto.
pub fn parse_chat_tools(body: &[u8]) -> Result<ModelTurn, BackendError> {
    let response = serde_json::from_slice::<MessagesResponse>(body)
        .map_err(|_| BackendError::Failed("respuesta del modelo ilegible".into()))?;
    let mut text = String::new();
    let mut calls = Vec::new();
    for block in response.content {
        match block {
            ContentBlock::Text { text: chunk } => text.push_str(&chunk),
            ContentBlock::ToolUse { id, name, input } => calls.push(ToolCall {
                id,
                name,
                arguments: input,
            }),
            ContentBlock::Other => {}
        }
    }
    if !calls.is_empty() {
        return Ok(ModelTurn::Calls(calls));
    }
    if text.is_empty() {
        return Err(BackendError::Failed("el modelo respondió sin texto".into()));
    }
    Ok(ModelTurn::Text(text))
}

/// La respuesta de `/models`: los ids de los modelos.
pub fn parse_models(body: &[u8]) -> Result<Vec<String>, BackendError> {
    serde_json::from_slice::<ModelsResponse>(body)
        .map(|models| models.data.into_iter().map(|model| model.id).collect())
        .map_err(|_| BackendError::Failed("lista de modelos ilegible".into()))
}

#[cfg(test)]
mod tests {
    /// El tope del contrato, escrito a mano: si alguien lo sube, estas pruebas lo notan.
    const TOPE: usize = 256 * 1024;

    use super::*;
    use crate::test_support::{
        client, closed_port_url, local_selection, FakeServer, FixedKey, Reply,
    };

    const MODELS: &str = r#"{"data":[{"id":"claude-a"},{"id":"claude-b"}]}"#;
    const MESSAGE: &str = r#"{"content":[{"type":"text","text":"Hola, soy Lince."}]}"#;

    fn backend(
        server: &FakeServer,
        model: Option<&str>,
        key: Option<&str>,
    ) -> (AnthropicBackend, Arc<FixedKey>) {
        let secrets = FixedKey::new(key);
        let backend = AnthropicBackend::new(
            client(),
            local_selection("anthropic", &server.url("/v1"), model),
            secrets.clone(),
        );
        (backend, secrets)
    }

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            content: text.into(),
        }
    }

    /// Un servidor con la forma de Anthropic que contesta `chat` a `/messages`.
    async fn anthropic(chat: impl Fn() -> Reply + Send + Sync + 'static) -> FakeServer {
        FakeServer::start(move |pedido| match pedido.path.as_str() {
            "/v1/models" => Reply::json(MODELS),
            "/v1/messages" => chat(),
            _ => Reply::status(404),
        })
        .await
    }

    #[test]
    fn parse_chat_une_el_texto_de_los_bloques_de_texto() {
        let body = r#"{"content":[{"type":"text","text":"uno "},{"type":"thinking","thinking":"x"},{"type":"text","text":"dos"}]}"#;
        assert_eq!(parse_chat(body.as_bytes()).unwrap(), "uno dos");
    }

    #[test]
    fn parse_chat_sin_texto_da_fallo_sin_texto() {
        for body in [
            &br#"{"content":[]}"#[..],
            br#"{"content":[{"type":"tool_use","id":"a","name":"n","input":{}}]}"#,
        ] {
            assert_eq!(
                parse_chat(body).unwrap_err(),
                BackendError::Failed("el modelo respondió sin texto".into())
            );
        }
    }

    #[test]
    fn parse_chat_ilegible_da_fallo() {
        for body in [&b"no es json"[..], b"{}", br#"{"content":"x"}"#] {
            match parse_chat(body) {
                Err(BackendError::Failed(text)) => assert!(text.contains("ilegible")),
                other => panic!("se esperaba Failed, dio {other:?}"),
            }
        }
    }

    #[test]
    fn parse_models_lee_los_ids_y_rechaza_lo_ilegible() {
        assert_eq!(
            parse_models(MODELS.as_bytes()).unwrap(),
            ["claude-a", "claude-b"]
        );
        assert!(matches!(parse_models(b"[]"), Err(BackendError::Failed(_))));
    }

    #[test]
    fn los_errores_de_json_no_repiten_lo_que_mando_el_servidor() {
        // serde cita el valor que no esperaba: no debe llegar al registro ni a la persona.
        let chat = parse_chat(br#"{"content":"SECRETO-DEL-SERVIDOR"}"#).unwrap_err();
        let tools = parse_chat_tools(br#"{"content":"SECRETO-DEL-SERVIDOR"}"#).unwrap_err();
        let lista = parse_models(br#"{"data":"SECRETO-DEL-SERVIDOR"}"#).unwrap_err();
        assert_eq!(
            chat,
            BackendError::Failed("respuesta del modelo ilegible".into())
        );
        assert_eq!(tools, chat);
        assert_eq!(
            lista,
            BackendError::Failed("lista de modelos ilegible".into())
        );
    }

    #[tokio::test]
    async fn el_chat_va_a_messages_con_max_tokens_stream_apagado_y_el_system_aparte() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (backend, _) = backend(&server, Some("claude-local"), None);
        let thread = [
            Message {
                role: Role::System,
                content: "sé breve".into(),
            },
            user("hola"),
            Message {
                role: Role::Assistant,
                content: "buenas".into(),
            },
            user("¿qué tal?"),
        ];

        let reply = backend.chat(&thread).await.unwrap();

        assert_eq!(reply, "Hola, soy Lince.");
        let pedidos = server.captured();
        assert_eq!(
            pedidos.len(),
            1,
            "con modelo configurado no se pide la lista"
        );
        assert_eq!(pedidos[0].method, "POST");
        assert_eq!(pedidos[0].path, "/v1/messages");
        assert_eq!(
            pedidos[0].json(),
            serde_json::json!({
                "model": "claude-local",
                "max_tokens": MAX_TOKENS,
                "system": "sé breve",
                "messages": [
                    {"role": "user", "content": "hola"},
                    {"role": "assistant", "content": "buenas"},
                    {"role": "user", "content": "¿qué tal?"},
                ],
                "stream": false
            })
        );
    }

    #[tokio::test]
    async fn sin_system_el_cuerpo_no_lleva_el_campo() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (backend, _) = backend(&server, Some("m"), None);
        backend.chat(&[user("hola")]).await.unwrap();
        assert!(server.captured()[0].json().get("system").is_none());
    }

    #[tokio::test]
    async fn varios_turnos_de_sistema_se_unen_en_el_campo_system() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (backend, _) = backend(&server, Some("m"), None);
        let system = |text: &str| Message {
            role: Role::System,
            content: text.into(),
        };
        backend
            .chat(&[system("uno"), user("hola"), system("dos")])
            .await
            .unwrap();
        let sent = server.captured()[0].json();
        assert_eq!(sent["system"], "uno\n\ndos");
        assert_eq!(sent["messages"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sin_modelo_configurado_el_chat_usa_el_primero_de_la_lista() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (backend, _) = backend(&server, None, None);
        backend.chat(&[user("hola")]).await.unwrap();
        let chat = server
            .captured()
            .into_iter()
            .find(|p| p.method == "POST")
            .unwrap();
        assert_eq!(chat.json()["model"], "claude-a");
    }

    #[tokio::test]
    async fn models_lista_los_ids_del_servidor() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (backend, _) = backend(&server, None, None);
        assert_eq!(backend.models().await.unwrap(), ["claude-a", "claude-b"]);
        assert_eq!(server.captured()[0].path, "/v1/models");
        assert_eq!(server.captured()[0].method, "GET");
    }

    #[tokio::test]
    async fn active_model_pregunta_la_lista_aunque_haya_modelo_configurado() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (backend, _) = backend(&server, Some("otro"), None);
        let active = backend.active_model().await.unwrap();
        assert_eq!(active.name, "otro");
        assert_eq!(active.provider, "anthropic");
        assert_eq!(server.captured().len(), 1);
    }

    #[tokio::test]
    async fn active_model_sin_configurar_trae_el_primero_y_sin_ninguno_da_no_disponible() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (backend, _) = backend(&server, None, None);
        assert_eq!(backend.active_model().await.unwrap().name, "claude-a");

        let vacio = FakeServer::start(|_| Reply::json(r#"{"data":[]}"#)).await;
        let (backend, _) = self::backend(&vacio, None, None);
        for result in [
            backend.active_model().await.map(drop),
            backend.chat(&[user("hola")]).await.map(drop),
        ] {
            match result {
                Err(BackendError::Unavailable(text)) => assert!(text.contains("ningún modelo")),
                other => panic!("se esperaba Unavailable, dio {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn con_clave_va_en_x_api_key_sin_bearer_y_siempre_con_la_version() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (con_clave, secrets) = backend(&server, Some("m"), Some("sk-ant-prueba"));
        con_clave.chat(&[user("hola")]).await.unwrap();
        con_clave.models().await.unwrap();
        for pedido in server.captured() {
            assert_eq!(pedido.header("x-api-key"), Some("sk-ant-prueba"));
            assert_eq!(pedido.header("anthropic-version"), Some(ANTHROPIC_VERSION));
            assert_eq!(pedido.header("authorization"), None);
        }
        // La clave se pide por la dirección base normalizada.
        assert!(secrets
            .asked
            .lock()
            .iter()
            .all(|url| url == &server.url("/v1/")));

        let otro = anthropic(|| Reply::json(MESSAGE)).await;
        let (sin_clave, _) = backend(&otro, Some("m"), None);
        sin_clave.chat(&[user("hola")]).await.unwrap();
        let pedido = &otro.captured()[0];
        assert_eq!(pedido.header("x-api-key"), None);
        assert_eq!(pedido.header("authorization"), None);
        assert_eq!(pedido.header("anthropic-version"), Some(ANTHROPIC_VERSION));
    }

    #[tokio::test]
    async fn un_401_o_un_403_dan_no_disponible_con_el_motivo_y_sin_la_clave() {
        for status in [401, 403] {
            let server = FakeServer::start(move |_| Reply::status(status)).await;
            let (backend, _) = backend(&server, Some("m"), Some("sk-ant-prueba"));
            for result in [
                backend.chat(&[user("hola")]).await.map(drop),
                backend.models().await.map(drop),
                backend.active_model().await.map(drop),
            ] {
                match result {
                    Err(BackendError::Unavailable(text)) => {
                        assert!(text.contains("pide una clave"), "{status}: {text}");
                        assert!(text.contains(ITEM_SERVICE));
                        assert!(!text.contains("sk-ant-prueba"));
                    }
                    other => panic!("{status}: se esperaba Unavailable, dio {other:?}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn otro_estado_de_error_da_fallo_con_el_estado() {
        let server = anthropic(|| Reply::status(500)).await;
        let (backend, _) = backend(&server, Some("m"), None);
        match backend.chat(&[user("hola")]).await {
            Err(BackendError::Failed(text)) => assert!(text.contains("500")),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn una_respuesta_con_json_invalido_da_fallo() {
        let server = anthropic(|| Reply::json("<html>no es json</html>")).await;
        let (backend, _) = backend(&server, Some("m"), None);
        match backend.chat(&[user("hola")]).await {
            Err(BackendError::Failed(text)) => assert!(text.contains("ilegible")),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn un_cuerpo_de_mas_de_256_kib_se_corta() {
        let enorme = format!(
            r#"{{"content":[{{"type":"text","text":"{}"}}]}}"#,
            "a".repeat(TOPE)
        );
        let server = anthropic(move || Reply::json(&enorme)).await;
        let (backend, _) = backend(&server, Some("m"), None);
        match backend.chat(&[user("hola")]).await {
            Err(BackendError::Failed(text)) => assert!(text.contains("tope")),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }

    #[tokio::test]
    async fn una_redireccion_no_se_sigue_y_la_clave_no_llega_al_otro_servidor() {
        let destino = FakeServer::start(|_| Reply::json(MODELS)).await;
        let url = destino.url("/robado");
        let origen = FakeServer::start(move |_| Reply::redirect(&url)).await;
        let (backend, _) = backend(&origen, Some("m"), Some("sk-ant-prueba"));

        let result = backend.chat(&[user("hola")]).await;

        assert!(matches!(result, Err(BackendError::Failed(_))), "{result:?}");
        assert_eq!(origen.captured().len(), 1);
        assert!(destino.captured().is_empty());
    }

    #[tokio::test]
    async fn sin_servidor_da_no_disponible_con_la_direccion() {
        let url = closed_port_url();
        let backend = AnthropicBackend::new(
            client(),
            local_selection("anthropic", &format!("{url}v1"), Some("m")),
            FixedKey::new(None),
        );
        match backend.chat(&[user("hola")]).await {
            Err(BackendError::Unavailable(text)) => assert!(text.contains("no responde")),
            other => panic!("se esperaba Unavailable, dio {other:?}"),
        }
    }
}

#[cfg(test)]
#[path = "anthropic_tools_tests.rs"]
mod tools_tests;
