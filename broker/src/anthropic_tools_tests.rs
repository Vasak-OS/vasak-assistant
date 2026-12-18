//! Pruebas del camino de herramientas de Anthropic: lo que se manda a
//! `/messages` (`tools` con `input_schema`, bloques `tool_use` del asistente y
//! `tool_result` del resultado) y cómo se leen los bloques de la respuesta.

use serde_json::json;

use super::*;
use crate::test_support::{
    api_server, client, local_selection, search_tool, tool_roundtrip_thread, user_thread,
    FakeServer, FixedKey, Reply,
};

const MODELS: &str = r#"{"data":[{"id":"claude-a"}]}"#;

async fn server(chat: impl Fn() -> Reply + Send + Sync + 'static) -> FakeServer {
    api_server("/v1/messages", MODELS, chat).await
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

#[tokio::test]
async fn chat_tools_manda_tools_con_input_schema_y_el_hilo_en_bloques_nativos() {
    let server = server(|| Reply::json(r#"{"content":[{"type":"text","text":"ok"}]}"#)).await;
    let thread = tool_roundtrip_thread("toolu_1");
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
}

// ── corte por max_tokens ──────────────────────────────────────────────────────

#[test]
fn una_respuesta_cortada_por_max_tokens_es_un_fallo_y_no_texto_a_medias() {
    let cortada = br#"{"content":[{"type":"text","text":"a medias"}],"stop_reason":"max_tokens"}"#;
    assert!(
        matches!(parse_chat(cortada), Err(BackendError::Failed(m)) if m.contains("límite de tokens"))
    );
    assert!(matches!(
        parse_chat_tools(cortada),
        Err(BackendError::Failed(_))
    ));

    // También con llamadas: no se devuelven llamadas incompletas.
    let con_llamada = br#"{"content":[{"type":"tool_use","id":"a","name":"n","input":{}}],"stop_reason":"max_tokens"}"#;
    assert!(matches!(
        parse_chat_tools(con_llamada),
        Err(BackendError::Failed(_))
    ));
}

#[test]
fn una_respuesta_con_otro_motivo_de_fin_se_lee_como_siempre() {
    for reason in ["end_turn", "stop_sequence"] {
        let body =
            format!(r#"{{"content":[{{"type":"text","text":"ok"}}],"stop_reason":"{reason}"}}"#);
        assert_eq!(parse_chat(body.as_bytes()).unwrap(), "ok");
        assert_eq!(
            parse_chat_tools(body.as_bytes()).unwrap(),
            ModelTurn::Text("ok".into())
        );
    }
    let llamada = br#"{"content":[{"type":"tool_use","id":"a","name":"n","input":{}}],"stop_reason":"tool_use"}"#;
    assert!(matches!(
        parse_chat_tools(llamada).unwrap(),
        ModelTurn::Calls(_)
    ));
}

// ── paginación de /models ─────────────────────────────────────────────────────

#[tokio::test]
async fn al_listar_modelos_pide_la_pagina_maxima() {
    let server = server(|| Reply::status(500)).await;

    let models = backend(&server).models().await.unwrap();

    assert_eq!(models, ["claude-a"]);
    assert_eq!(server.captured()[0].path, "/v1/models?limit=1000");
}

#[tokio::test]
async fn al_listar_modelos_sigue_las_paginas_con_after_id_hasta_que_no_hay_mas() {
    let server = FakeServer::start(|pedido| {
        if pedido.path.contains("after_id=b") {
            Reply::json(r#"{"data":[{"id":"c"}],"has_more":false}"#)
        } else {
            Reply::json(r#"{"data":[{"id":"a"},{"id":"b"}],"has_more":true,"last_id":"b"}"#)
        }
    })
    .await;

    let models = backend(&server).models().await.unwrap();

    assert_eq!(models, ["a", "b", "c"]);
    let paths: Vec<_> = server.captured().into_iter().map(|p| p.path).collect();
    assert_eq!(
        paths,
        ["/v1/models?limit=1000", "/v1/models?limit=1000&after_id=b"]
    );
}

/// Una página de ~180 KiB de ids (cada una bajo el tope de lectura de 256 KiB).
fn big_page(tag: &str, more: Option<&str>) -> String {
    let ids: Vec<String> = (0..1800)
        .map(|n| format!(r#"{{"id":"{tag}-{n}-{}"}}"#, "x".repeat(90)))
        .collect();
    let cursor = more.map_or(String::new(), |c| format!(r#","last_id":"{c}""#));
    format!(
        r#"{{"data":[{}],"has_more":{}{cursor}}}"#,
        ids.join(","),
        more.is_some()
    )
}

#[tokio::test]
async fn una_lista_de_modelos_que_no_entra_en_un_marco_es_un_fallo_y_no_una_lista_enorme() {
    let pages = [
        big_page("p1", Some("c1")),
        big_page("p2", Some("c2")),
        big_page("p3", None),
    ];
    let server = FakeServer::start(move |pedido| {
        let page = if pedido.path.contains("after_id=c2") {
            &pages[2]
        } else if pedido.path.contains("after_id=c1") {
            &pages[1]
        } else {
            &pages[0]
        };
        Reply::json(page)
    })
    .await;

    let result = backend(&server).models().await;

    assert!(
        matches!(&result, Err(BackendError::Failed(m)) if m.contains("demasiado grande")),
        "se esperaba un fallo por tamaño, llegó {:?}",
        result.map(|ids| ids.len())
    );
}

#[tokio::test]
async fn el_tope_de_bytes_cuenta_el_id_serializado_y_no_su_largo_decodificado() {
    // Cada id decodificado son 100 barras invertidas; en JSON cada una se
    // escribe `\\`. 3 × 1000 ids = ~309 KB contados por largo, pero ~609 KB al
    // serializar la lista: pasa el tope del marco aunque el largo crudo no.
    let id = format!(r#"{{"id":"{}"}}"#, r"\\".repeat(100));
    let page = |more: Option<&str>| {
        let cursor = more.map_or(String::new(), |c| format!(r#","last_id":"{c}""#));
        format!(
            r#"{{"data":[{}],"has_more":{}{cursor}}}"#,
            vec![id.as_str(); 1000].join(","),
            more.is_some()
        )
    };
    let pages = [page(Some("c1")), page(Some("c2")), page(None)];
    let server = FakeServer::start(move |pedido| {
        let n = ["after_id=c1", "after_id=c2"]
            .iter()
            .position(|q| pedido.path.contains(q))
            .map_or(0, |i| i + 1);
        Reply::json(&pages[n])
    })
    .await;

    let result = backend(&server).models().await;

    assert!(
        matches!(&result, Err(BackendError::Failed(m)) if m.contains("demasiado grande")),
        "se esperaba un fallo por tamaño, llegó {:?}",
        result.map(|ids| ids.len())
    );
}

fn es_lista_incompleta(result: &Result<Vec<String>, BackendError>) -> bool {
    matches!(result, Err(BackendError::Failed(m)) if m.contains("incompleta"))
}

#[tokio::test]
async fn un_servidor_que_siempre_dice_has_more_corta_en_el_tope_con_fallo() {
    let server = FakeServer::start(|_| {
        Reply::json(r#"{"data":[{"id":"x"}],"has_more":true,"last_id":"x"}"#)
    })
    .await;

    let result = backend(&server).models().await;

    assert!(es_lista_incompleta(&result), "{result:?}");
    assert_eq!(
        server.captured().len(),
        50,
        "no corta en el tope de páginas"
    );
}

#[tokio::test]
async fn has_more_sin_cursor_es_un_fallo_de_lista_incompleta() {
    let server =
        FakeServer::start(|_| Reply::json(r#"{"data":[{"id":"a"}],"has_more":true}"#)).await;

    let result = backend(&server).models().await;

    assert!(es_lista_incompleta(&result), "{result:?}");
    assert_eq!(server.captured().len(), 1);
}

// ── tool_result en paralelo ───────────────────────────────────────────────────

fn tool_result(id: &str) -> ChatMessage {
    ChatMessage::Tool {
        id: id.into(),
        content: format!("resultado de {id}"),
    }
}

#[test]
fn los_resultados_consecutivos_van_en_un_solo_turno_user_apareados_por_id() {
    let (_, turns) = split_chat_messages(&[
        ChatMessage::User("buscá".into()),
        tool_result("toolu_1"),
        tool_result("toolu_2"),
    ]);

    assert_eq!(
        turns,
        [
            json!({"role": "user", "content": "buscá"}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "resultado de toolu_1"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "resultado de toolu_2"},
            ]}),
        ]
    );
}

#[test]
fn un_solo_resultado_sigue_siendo_un_turno_user_con_un_bloque() {
    let (_, turns) = split_chat_messages(&[tool_result("toolu_1")]);

    assert_eq!(
        turns,
        [json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "resultado de toolu_1"},
        ]})]
    );
}

#[test]
fn un_resultado_tras_un_mensaje_de_texto_del_usuario_no_se_le_pega() {
    let (_, turns) = split_chat_messages(&[ChatMessage::User("hola".into()), tool_result("t")]);

    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["content"], "hola");
}
