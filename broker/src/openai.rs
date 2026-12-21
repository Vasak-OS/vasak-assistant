//! El backend genérico compatible con la API de OpenAI.
//!
//! `GET {base}/models` y `POST {base}/chat/completions` sin streaming. Lo
//! hablan el propio OpenAI y la mayoría de los proveedores, y también
//! llama.cpp server y LM Studio en la máquina. El andamiaje común —envío, lista
//! de modelos, las defensas de [`crate::http`] (tiempos, tope, sin redirecciones
//! ni proxy) y la clave del llavero en cada pedido— está en [`crate::backend`];
//! acá va sólo lo propio de OpenAI: la clave en `Authorization: Bearer`, la forma
//! del cuerpo y cómo se lee la respuesta.

use reqwest::RequestBuilder;
use serde::Deserialize;
use vasak_assistant_protocol::Message;

use vasak_assistant_ipc::{BackendError, ChatMessage, ModelTurn, ToolCall, ToolDef};

use crate::backend::{HttpBackend, Provider};
use crate::config::AuthMethod;
use crate::http;

pub use crate::backend::parse_models;

// El rasgo `ModelBackend` lo implementa `HttpBackend` en `crate::backend`; las
// pruebas lo necesitan en alcance para llamar `chat`/`models`/… sobre el backend.
#[cfg(test)]
use vasak_assistant_ipc::ModelBackend;

/// El backend compatible con OpenAI: [`HttpBackend`] con [`OpenAiProvider`].
pub type OpenAiBackend = HttpBackend<OpenAiProvider>;

#[derive(Default)]
pub struct OpenAiProvider;

impl Provider for OpenAiProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn chat_endpoint(&self) -> &'static str {
        "chat/completions"
    }

    /// Le pone la clave al pedido, si hay. `bearer_auth` marca la cabecera como
    /// sensible: no aparece en ningún `Debug`. OpenAI no usa el login web, así que
    /// `auth_method` se ignora: siempre `Authorization: Bearer`.
    fn authorize(
        &self,
        request: RequestBuilder,
        key: Option<&str>,
        _auth_method: AuthMethod,
    ) -> RequestBuilder {
        match key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    fn chat_body(&self, model: &str, messages: &[Message]) -> serde_json::Value {
        serde_json::json!({
            "model": model,
            "messages": messages,
            "stream": false,
        })
    }

    fn parse_chat(&self, body: &[u8]) -> Result<String, BackendError> {
        parse_chat(body)
    }

    /// Un turno con herramientas: igual que el chat pero manda las `tools` y lee
    /// `message.tool_calls`. Los argumentos de una `tool_call` van como **texto**
    /// (JSON serializado) y el resultado de una herramienta se aparea por
    /// `tool_call_id` (ver [`openai_message`]).
    fn tools_body(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> serde_json::Value {
        serde_json::json!({
            "model": model,
            "messages": messages.iter().map(openai_message).collect::<Vec<_>>(),
            "stream": false,
            "tools": tools.iter().map(http::tool_spec).collect::<Vec<_>>(),
        })
    }

    fn parse_chat_tools(&self, body: &[u8]) -> Result<ModelTurn, BackendError> {
        parse_chat_tools(body)
    }
}

// ── Lo que va y viene ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
}

#[derive(Deserialize)]
struct ChoiceMessage {
    /// Puede venir `null` (una llamada a herramienta, un rechazo).
    content: Option<String>,
}

/// La respuesta de `/chat/completions`: el texto de la primera opción.
pub fn parse_chat(body: &[u8]) -> Result<String, BackendError> {
    let response = serde_json::from_slice::<ChatResponse>(body)
        .map_err(|_| BackendError::Failed("respuesta del modelo ilegible".into()))?;
    response
        .choices
        .into_iter()
        .next()
        .and_then(|choice| choice.message.content)
        .ok_or_else(|| BackendError::Failed("el modelo respondió sin texto".into()))
}

// ── Las herramientas (tool calling) ─────────────────────────────────────────────

/// Un mensaje del hilo en el formato de OpenAI. A diferencia de Ollama, los
/// argumentos de una `tool_call` van como **texto** (JSON serializado) y el
/// resultado de una herramienta se aparea por `tool_call_id`.
fn openai_message(message: &ChatMessage) -> serde_json::Value {
    use serde_json::json;
    match message {
        ChatMessage::System(content) => json!({"role": "system", "content": content}),
        ChatMessage::User(content) => json!({"role": "user", "content": content}),
        ChatMessage::Assistant { text, calls } if calls.is_empty() => {
            json!({"role": "assistant", "content": text})
        }
        ChatMessage::Assistant { text, calls } => json!({
            "role": "assistant",
            "content": text,
            "tool_calls": calls
                .iter()
                .map(|call| json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": call.arguments.to_string(),
                    },
                }))
                .collect::<Vec<_>>(),
        }),
        ChatMessage::Tool { id, content } => {
            json!({"role": "tool", "tool_call_id": id, "content": content})
        }
    }
}

#[derive(Deserialize)]
struct ToolsChatResponse {
    choices: Vec<ToolsChoice>,
}

#[derive(Deserialize)]
struct ToolsChoice {
    message: ToolsMessage,
}

#[derive(Deserialize)]
struct ToolsMessage {
    /// Puede venir `null` cuando el turno es sólo llamadas a herramientas.
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OpenAiToolCall>,
}

#[derive(Deserialize)]
struct OpenAiToolCall {
    /// OpenAI lo manda; un servidor compatible que no lo haga recibe uno generado.
    #[serde(default)]
    id: String,
    function: OpenAiToolFunction,
}

#[derive(Deserialize)]
struct OpenAiToolFunction {
    name: String,
    /// OpenAI manda los argumentos como texto (JSON serializado), no como objeto.
    #[serde(default)]
    arguments: String,
}

/// La respuesta de `/chat/completions` con herramientas: o el texto de la
/// primera opción, o las llamadas que pidió el modelo.
pub fn parse_chat_tools(body: &[u8]) -> Result<ModelTurn, BackendError> {
    let response = serde_json::from_slice::<ToolsChatResponse>(body)
        .map_err(|_| BackendError::Failed("respuesta del modelo ilegible".into()))?;
    let message = response
        .choices
        .into_iter()
        .next()
        .map(|choice| choice.message)
        .ok_or_else(|| BackendError::Failed("el modelo respondió sin texto".into()))?;
    if message.tool_calls.is_empty() {
        let text = message
            .content
            .ok_or_else(|| BackendError::Failed("el modelo respondió sin texto".into()))?;
        return Ok(ModelTurn::Text(text));
    }
    Ok(ModelTurn::Calls(
        message
            .tool_calls
            .into_iter()
            .map(|call| ToolCall {
                id: if call.id.is_empty() {
                    uuid::Uuid::new_v4().to_string()
                } else {
                    call.id
                },
                name: call.function.name,
                arguments: parse_arguments(&call.function.arguments),
            })
            .collect(),
    ))
}

/// Los argumentos de una `tool_call` de OpenAI vienen como texto JSON. Vacío o
/// ilegible → objeto vacío: la habilidad reportará lo que falte (nunca roto).
fn parse_arguments(raw: &str) -> serde_json::Value {
    if raw.trim().is_empty() {
        return serde_json::json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        api_server, http_backend, user_message, FakeServer, FixedKey, Reply,
    };
    use std::sync::Arc;

    const MODELS: &str = r#"{"data":[{"id":"modelo-a"},{"id":"modelo-b"}]}"#;
    const COMPLETION: &str =
        r#"{"choices":[{"message":{"role":"assistant","content":"Hola, soy Lince."}}]}"#;

    fn backend(
        server: &FakeServer,
        model: Option<&str>,
        key: Option<&str>,
    ) -> (OpenAiBackend, Arc<FixedKey>) {
        http_backend("openai", server, model, key)
    }

    /// Un servidor compatible con OpenAI que contesta `chat` a `/chat/completions`.
    async fn openai(chat: impl Fn() -> Reply + Send + Sync + 'static) -> FakeServer {
        api_server("/v1/chat/completions", MODELS, chat).await
    }

    #[tokio::test]
    async fn al_listar_modelos_pide_models_sin_parametros_de_pagina() {
        let server = openai(|| Reply::status(500)).await;
        let (backend, _) = backend(&server, None, None);

        backend.models().await.unwrap();

        assert_eq!(server.captured()[0].path, "/v1/models");
    }

    #[test]
    fn parse_chat_toma_el_texto_de_la_primera_opcion() {
        let body = r#"{"choices":[{"message":{"content":"uno"}},{"message":{"content":"dos"}}]}"#;
        assert_eq!(parse_chat(body.as_bytes()).unwrap(), "uno");
    }

    #[test]
    fn parse_chat_sin_opciones_o_sin_texto_o_ilegible_da_fallo() {
        for body in [
            &br#"{"choices":[]}"#[..],
            br#"{"choices":[{"message":{"content":null}}]}"#,
            br#"{"choices":[{"message":{}}]}"#,
            b"no es json",
            b"{}",
        ] {
            assert!(
                matches!(parse_chat(body), Err(BackendError::Failed(_))),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[tokio::test]
    async fn el_chat_manda_el_modelo_la_conversacion_y_stream_apagado_a_la_ruta_correcta() {
        let server = openai(|| Reply::json(COMPLETION)).await;
        let (backend, _) = backend(&server, Some("gpt-local"), None);

        let reply = backend.chat(&[user_message("hola")]).await.unwrap();

        assert_eq!(reply, "Hola, soy Lince.");
        let pedidos = server.captured();
        assert_eq!(
            pedidos.len(),
            1,
            "con modelo configurado no se pide la lista"
        );
        assert_eq!(pedidos[0].method, "POST");
        assert_eq!(pedidos[0].path, "/v1/chat/completions");
        assert_eq!(
            pedidos[0].json(),
            serde_json::json!({
                "model": "gpt-local",
                "messages": [{"role": "user", "content": "hola"}],
                "stream": false
            })
        );
    }

    #[tokio::test]
    async fn con_clave_en_el_llavero_va_como_bearer_y_sin_clave_no_hay_autorizacion() {
        let server = openai(|| Reply::json(COMPLETION)).await;
        let (con_clave, secrets) = backend(&server, Some("m"), Some("sk-prueba"));
        con_clave.chat(&[user_message("hola")]).await.unwrap();
        con_clave.models().await.unwrap();
        for pedido in server.captured() {
            assert_eq!(pedido.header("authorization"), Some("Bearer sk-prueba"));
        }
        // La clave se pide por la dirección base normalizada.
        assert!(secrets
            .asked
            .lock()
            .iter()
            .all(|url| url == &server.url("/v1/")));

        let otro = openai(|| Reply::json(COMPLETION)).await;
        let (sin_clave, _) = backend(&otro, Some("m"), None);
        sin_clave.chat(&[user_message("hola")]).await.unwrap();
        assert_eq!(otro.captured()[0].header("authorization"), None);
    }

    #[test]
    fn los_errores_de_json_no_repiten_lo_que_mando_el_servidor() {
        // serde cita el valor que no esperaba: no debe llegar al registro ni a la persona.
        let chat = parse_chat(br#"{"choices":"SECRETO-DEL-SERVIDOR"}"#).unwrap_err();
        let lista = parse_models(br#"{"data":"SECRETO-DEL-SERVIDOR"}"#).unwrap_err();
        assert_eq!(
            chat,
            BackendError::Failed("respuesta del modelo ilegible".into())
        );
        assert_eq!(
            lista,
            BackendError::Failed("lista de modelos ilegible".into())
        );
    }
}

#[cfg(test)]
#[path = "openai_tools_tests.rs"]
mod tools_tests;
