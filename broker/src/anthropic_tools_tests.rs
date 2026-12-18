//! Pruebas del camino de herramientas de Anthropic: lo que se manda a
//! `/messages` (`tools` con `input_schema`, bloques `tool_use` del asistente y
//! `tool_result` del resultado) y cómo se leen los bloques de la respuesta.

use serde_json::json;

use super::*;
use crate::test_support::{client, local_selection, FakeServer, FixedKey, Reply};

const MODELS: &str = r#"{"data":[{"id":"claude-a"}]}"#;

fn search_tool() -> ToolDef {
    ToolDef {
        name: "search_mail".into(),
        description: "busca".into(),
        parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
    }
}

fn user_thread() -> Vec<ChatMessage> {
    vec![ChatMessage::User("hola".into())]
}

async fn server(chat: impl Fn() -> Reply + Send + Sync + 'static) -> FakeServer {
    FakeServer::start(move |pedido| match pedido.path.as_str() {
        "/v1/models" => Reply::json(MODELS),
        "/v1/messages" => chat(),
        _ => Reply::status(404),
    })
    .await
}

fn backend_with(server: &FakeServer, key: Option<&str>) -> AnthropicBackend {
    AnthropicBackend::new(
        client(),
        local_selection("anthropic", &server.url("/v1"), Some("m")),
        FixedKey::new(key),
    )
}

fn backend(server: &FakeServer) -> AnthropicBackend {
    backend_with(server, None)
}

fn messages_request(server: &FakeServer) -> serde_json::Value {
    server
        .captured()
        .iter()
        .find(|p| p.path == "/v1/messages")
        .expect("hubo un pedido a /messages")
        .json()
}

#[test]
fn anthropic_declara_soporte_de_herramientas() {
    let selection = local_selection("anthropic", "http://127.0.0.1:8080/v1", None);
    assert!(AnthropicBackend::new(client(), selection, FixedKey::new(None)).supports_tools());
}

#[tokio::test]
async fn chat_tools_manda_tools_con_input_schema_y_el_hilo_en_bloques_nativos() {
    let server = server(|| Reply::json(r#"{"content":[{"type":"text","text":"ok"}]}"#)).await;
    let thread = vec![
        ChatMessage::System("sistema".into()),
        ChatMessage::User("buscá facturas".into()),
        ChatMessage::Assistant {
            text: String::new(),
            calls: vec![ToolCall {
                id: "toolu_1".into(),
                name: "search_mail".into(),
                arguments: json!({"query": "factura"}),
            }],
        },
        ChatMessage::Tool {
            id: "toolu_1".into(),
            content: "2 resultados".into(),
        },
        ChatMessage::Assistant {
            text: "listo".into(),
            calls: vec![],
        },
    ];
    backend(&server)
        .chat_tools(&thread, &[search_tool()])
        .await
        .unwrap();

    let sent = messages_request(&server);
    assert_eq!(sent["model"], "m");
    assert_eq!(sent["stream"], false);
    assert_eq!(sent["max_tokens"], MAX_TOKENS);
    assert_eq!(sent["system"], "sistema");
    assert_eq!(
        sent["tools"],
        json!([{
            "name": "search_mail",
            "description": "busca",
            "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}},
        }])
    );
    assert!(sent["tools"][0].get("parameters").is_none());
    let messages = sent["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4, "el system no va entre los mensajes");
    assert_eq!(
        messages[0],
        json!({"role": "user", "content": "buscá facturas"})
    );
    // Sin texto, el asistente sólo lleva el bloque `tool_use`, con `input` como objeto.
    assert_eq!(
        messages[1],
        json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "search_mail", "input": {"query": "factura"}}
        ]})
    );
    // El resultado es un turno del usuario con `tool_result` apareado por id.
    assert_eq!(
        messages[2],
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "2 resultados"}
        ]})
    );
    assert_eq!(
        messages[3],
        json!({"role": "assistant", "content": [{"type": "text", "text": "listo"}]})
    );
}

#[tokio::test]
async fn un_turno_del_asistente_con_texto_y_llamadas_lleva_el_texto_primero() {
    let server = server(|| Reply::json(r#"{"content":[{"type":"text","text":"ok"}]}"#)).await;
    let thread = vec![
        ChatMessage::User("hola".into()),
        ChatMessage::Assistant {
            text: "voy a buscar".into(),
            calls: vec![ToolCall {
                id: "t1".into(),
                name: "search_mail".into(),
                arguments: json!({}),
            }],
        },
    ];
    backend(&server)
        .chat_tools(&thread, &[search_tool()])
        .await
        .unwrap();
    let content = &messages_request(&server)["messages"][1]["content"];
    assert_eq!(content[0], json!({"type": "text", "text": "voy a buscar"}));
    assert_eq!(content[1]["type"], "tool_use");
}

#[tokio::test]
async fn chat_tools_lee_las_llamadas_conservando_id_nombre_e_input() {
    let body = r#"{"content":[
        {"type":"text","text":"busco"},
        {"type":"tool_use","id":"toolu_abc","name":"search_mail","input":{"query":"factura"}}
    ]}"#
    .to_owned();
    let server = server(move || Reply::json(&body)).await;
    let turn = backend(&server)
        .chat_tools(&user_thread(), &[search_tool()])
        .await
        .unwrap();
    assert_eq!(
        turn,
        ModelTurn::Calls(vec![ToolCall {
            id: "toolu_abc".into(),
            name: "search_mail".into(),
            arguments: json!({"query": "factura"}),
        }])
    );
}

#[test]
fn varias_llamadas_conservan_el_orden() {
    let body = br#"{"content":[
        {"type":"tool_use","id":"a","name":"uno","input":{}},
        {"type":"tool_use","id":"b","name":"dos","input":{"x":1}}
    ]}"#;
    match parse_chat_tools(body).unwrap() {
        ModelTurn::Calls(calls) => {
            assert_eq!(
                calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
                ["a", "b"]
            );
            assert_eq!(calls[1].arguments, json!({"x": 1}));
        }
        other => panic!("se esperaban llamadas, dio {other:?}"),
    }
}

#[test]
fn una_respuesta_con_solo_texto_da_text_y_un_bloque_thinking_se_ignora() {
    let body = br#"{"content":[
        {"type":"thinking","thinking":"hmm","signature":"x"},
        {"type":"text","text":"Ho"},{"type":"text","text":"la"}
    ]}"#;
    assert_eq!(
        parse_chat_tools(body).unwrap(),
        ModelTurn::Text("Hola".into())
    );
}

#[test]
fn un_bloque_thinking_junto_a_una_llamada_no_la_rompe() {
    let body = br#"{"content":[
        {"type":"thinking","thinking":"hmm"},
        {"type":"tool_use","id":"a","name":"n","input":{}}
    ]}"#;
    assert!(matches!(parse_chat_tools(body).unwrap(), ModelTurn::Calls(c) if c.len() == 1));
}

#[test]
fn sin_texto_ni_llamadas_o_ilegible_da_fallo_sin_citar_al_servidor() {
    let sin_nada = br#"{"content":[{"type":"thinking","thinking":"CANARIO"}]}"#;
    let vacio = br#"{"content":[]}"#;
    let ilegible = br#"{"content":"CANARIO-DEL-SERVIDOR"}"#;
    for body in [&sin_nada[..], &vacio[..], &ilegible[..]] {
        match parse_chat_tools(body) {
            Err(BackendError::Failed(text)) => assert!(!text.contains("CANARIO"), "{text}"),
            other => panic!("se esperaba Failed, dio {other:?}"),
        }
    }
    assert_eq!(
        parse_chat_tools(b"no es json").unwrap_err(),
        BackendError::Failed("respuesta del modelo ilegible".into())
    );
}

#[tokio::test]
async fn un_401_o_un_403_en_chat_tools_dan_no_disponible_sin_la_clave() {
    for status in [401, 403] {
        let server = FakeServer::start(move |_| Reply::status(status)).await;
        let backend = backend_with(&server, Some("sk-ant-prueba"));
        match backend.chat_tools(&user_thread(), &[search_tool()]).await {
            Err(BackendError::Unavailable(text)) => {
                assert!(text.contains("pide una clave"), "{status}: {text}");
                assert!(!text.contains("sk-ant-prueba"));
            }
            other => panic!("{status}: se esperaba Unavailable, dio {other:?}"),
        }
    }
}
