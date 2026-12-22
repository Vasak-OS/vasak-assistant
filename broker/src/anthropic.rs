//! El backend nativo de Anthropic (Claude).
//!
//! `GET {base}/models` y `POST {base}/messages` sin streaming, la Messages API
//! propia de Anthropic. El andamiaje común —envío, lista de modelos, las defensas
//! de [`crate::http`] (tiempos, tope, sin redirecciones ni proxy) y la clave del
//! llavero en cada pedido— está en [`crate::backend`]; acá va sólo lo propio de
//! Anthropic. A diferencia del backend de OpenAI: la clave va en la cabecera
//! `x-api-key` (no `Authorization`), siempre acompañada de `anthropic-version`; el
//! `system` es un campo aparte, no un mensaje con rol; y `max_tokens` es
//! obligatorio. Las herramientas son las nativas (`tool_use` / `tool_result`).

use reqwest::header::HeaderValue;
use reqwest::RequestBuilder;
use serde::Deserialize;
use serde_json::json;
use vasak_assistant_protocol::{Message, Role};

use vasak_assistant_ipc::{BackendError, ChatMessage, ModelTurn, ToolCall, ToolDef};

use crate::backend::{HttpBackend, Provider};
use crate::config::AuthMethod;

pub use crate::backend::parse_models;

// El rasgo `ModelBackend` lo implementa `HttpBackend` en `crate::backend`; las
// pruebas lo necesitan en alcance para llamar `chat`/`models`/… sobre el backend.
#[cfg(test)]
use vasak_assistant_ipc::ModelBackend;

/// La versión de la API que se declara en cada pedido. Anthropic la exige; esta
/// es la estable que sirve para chat y herramientas.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic exige `max_tokens`. Alcanza para una respuesta del asistente, y el
/// cuerpo igual se corta en `MAX_RESPONSE_BYTES` ([`crate::http::read_capped`]).
const MAX_TOKENS: u32 = 4096;

/// El backend nativo de Anthropic: [`HttpBackend`] con [`AnthropicProvider`].
pub type AnthropicBackend = HttpBackend<AnthropicProvider>;

#[derive(Default)]
pub struct AnthropicProvider;

impl Provider for AnthropicProvider {
    fn name(&self) -> &'static str {
        "anthropic"
    }

    fn chat_endpoint(&self) -> &'static str {
        "messages"
    }

    /// Le pone la versión (siempre) y la credencial (si hay) al pedido. Con `ApiKey`
    /// va la clave en `x-api-key`; con `Oauth` (login web vía `ant`) va el token en
    /// `Authorization: Bearer`. La credencial va marcada como sensible: no aparece en
    /// ningún `Debug`.
    ///
    /// Riesgo localizado (login web): `POST /v1/messages` con un Bearer de `ant`
    /// debería andar sin cabecera beta. Si en runtime Anthropic devuelve 400/403
    /// pidiéndola, acá —y SÓLO en la rama `Oauth`— es trivial sumarla antes de poner
    /// el token:
    ///     let request = request.header("anthropic-beta", "oauth-2025-04-20");
    /// No se agrega ahora porque no debería hacer falta y tocaría sólo el caso OAuth.
    fn authorize(
        &self,
        request: RequestBuilder,
        credential: Option<&str>,
        auth_method: AuthMethod,
    ) -> RequestBuilder {
        let request = request.header("anthropic-version", ANTHROPIC_VERSION);
        match (auth_method, credential) {
            // Login web: el token como Bearer. `bearer_auth` marca la cabecera como
            // sensible. (Acá iría la cabecera beta si Anthropic la pidiera; ver arriba.)
            (AuthMethod::Oauth, Some(token)) => request.bearer_auth(token),
            // Clave de API: en `x-api-key`, no `Authorization`.
            (AuthMethod::ApiKey, Some(key)) => match HeaderValue::from_str(key) {
                Ok(mut value) => {
                    value.set_sensitive(true);
                    request.header("x-api-key", value)
                }
                // Una clave con bytes que no van en una cabecera: se manda sin
                // ella (Anthropic contesta 401, «no disponible» con el motivo).
                Err(_) => request,
            },
            // Sin credencial: se manda sin autorización (Anthropic contesta 401).
            (_, None) => request,
        }
    }

    fn chat_body(&self, model: &str, messages: &[Message]) -> serde_json::Value {
        let (system, turns) = split_messages(messages);
        request_body(model, system, turns, None)
    }

    fn parse_chat(&self, body: &[u8]) -> Result<String, BackendError> {
        parse_chat(body)
    }

    /// Un turno con herramientas: manda las `tools` y lee los bloques `tool_use`
    /// (ver [`split_chat_messages`] y [`tool_spec`]).
    fn tools_body(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> serde_json::Value {
        let (system, turns) = split_chat_messages(messages);
        let tools = tools.iter().map(tool_spec).collect::<Vec<_>>();
        request_body(model, system, turns, Some(tools))
    }

    fn parse_chat_tools(&self, body: &[u8]) -> Result<ModelTurn, BackendError> {
        parse_chat_tools(body)
    }

    /// `/models` pagina de a 20 por omisión; se pide el máximo (1000) para traer
    /// todos los modelos en una sola página (hoy hay bastante menos de 20).
    fn models_path(&self) -> &'static str {
        "models?limit=1000"
    }
}

// ── Lo que va ─────────────────────────────────────────────────────────────────

/// El cuerpo de `/messages`: el modelo, el tope obligatorio, la conversación, el
/// `system` aparte (si hay) y las herramientas (si hay). `stream` apagado.
fn request_body(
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
            ChatMessage::Tool { id, content } => {
                let block = json!({"type": "tool_result", "tool_use_id": id, "content": content});
                // Resultados de herramientas consecutivos (el modelo llamó varias en
                // paralelo) van como bloques `tool_result` en UN turno `user`, no uno
                // por turno: `api.anthropic.com` los fusionaría igual, pero una
                // pasarela propia podría no hacerlo. Un turno `user` de un resultado
                // tiene `content` de tipo arreglo; el de un mensaje `User` es texto.
                match turns.last_mut() {
                    Some(last) if last["role"] == "user" && last["content"].is_array() => {
                        if let Some(blocks) = last["content"].as_array_mut() {
                            blocks.push(block);
                        }
                    }
                    _ => turns.push(json!({"role": "user", "content": [block]})),
                }
            }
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
    /// Por qué terminó: `end_turn`, `tool_use`, `max_tokens`… Un `max_tokens` es un
    /// corte: la respuesta quedó incompleta y no se devuelve como si estuviera entera.
    #[serde(default)]
    stop_reason: Option<String>,
}

/// La respuesta se cortó por el tope de tokens (`stop_reason: "max_tokens"`): el
/// texto o las llamadas quedaron a medias. Se trata como fallo en vez de devolver
/// algo incompleto como si fuera la respuesta final.
fn cut_by_max_tokens(response: &MessagesResponse) -> Option<BackendError> {
    (response.stop_reason.as_deref() == Some("max_tokens")).then(|| {
        BackendError::Failed(
            "la respuesta del modelo se cortó por el límite de tokens y quedó incompleta".into(),
        )
    })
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

/// La respuesta de `/messages` sin herramientas: el texto de todos los bloques
/// de texto, unidos.
pub fn parse_chat(body: &[u8]) -> Result<String, BackendError> {
    let response = serde_json::from_slice::<MessagesResponse>(body)
        .map_err(|_| BackendError::Failed("respuesta del modelo ilegible".into()))?;
    if let Some(error) = cut_by_max_tokens(&response) {
        return Err(error);
    }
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
    if let Some(error) = cut_by_max_tokens(&response) {
        return Err(error);
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        api_server, http_backend, user_message, FakeServer, FixedKey, Reply,
    };
    use std::sync::Arc;

    const MODELS: &str = r#"{"data":[{"id":"claude-a"},{"id":"claude-b"}]}"#;
    const MESSAGE: &str = r#"{"content":[{"type":"text","text":"Hola, soy Lince."}]}"#;

    fn backend(
        server: &FakeServer,
        model: Option<&str>,
        key: Option<&str>,
    ) -> (AnthropicBackend, Arc<FixedKey>) {
        http_backend("anthropic", server, model, key)
    }

    /// Un servidor con la forma de Anthropic que contesta `chat` a `/messages`.
    async fn anthropic(chat: impl Fn() -> Reply + Send + Sync + 'static) -> FakeServer {
        api_server("/v1/messages", MODELS, chat).await
    }

    #[tokio::test]
    async fn un_410_en_messages_da_no_disponible_con_el_modelo() {
        let server = FakeServer::start(|_| Reply::status(410)).await;
        let (backend, _) = backend(&server, Some("claude-vieja"), Some("sk-prueba"));
        match backend.chat(&[user_message("hola")]).await {
            Err(BackendError::Unavailable(text)) => {
                assert!(text.contains("claude-vieja"), "{text}");
                assert!(!text.contains("sk-prueba"), "{text}");
            }
            other => panic!("se esperaba Unavailable, dio {other:?}"),
        }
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
            user_message("hola"),
            Message {
                role: Role::Assistant,
                content: "buenas".into(),
            },
            user_message("¿qué tal?"),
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
        backend.chat(&[user_message("hola")]).await.unwrap();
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
            .chat(&[system("uno"), user_message("hola"), system("dos")])
            .await
            .unwrap();
        let sent = server.captured()[0].json();
        assert_eq!(sent["system"], "uno\n\ndos");
        assert_eq!(sent["messages"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn con_clave_va_en_x_api_key_sin_bearer_y_siempre_con_la_version() {
        let server = anthropic(|| Reply::json(MESSAGE)).await;
        let (con_clave, secrets) = backend(&server, Some("m"), Some("sk-ant-prueba"));
        con_clave.chat(&[user_message("hola")]).await.unwrap();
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
        sin_clave.chat(&[user_message("hola")]).await.unwrap();
        let pedido = &otro.captured()[0];
        assert_eq!(pedido.header("x-api-key"), None);
        assert_eq!(pedido.header("authorization"), None);
        assert_eq!(pedido.header("anthropic-version"), Some(ANTHROPIC_VERSION));
    }
}

#[cfg(test)]
#[path = "anthropic_tools_tests.rs"]
mod tools_tests;
