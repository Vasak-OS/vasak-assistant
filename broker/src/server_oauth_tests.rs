//! El login web (OAuth) en el broker: con qué cabecera sale el pedido a Anthropic
//! según el método del sobre, y que el token nunca se filtra. La fuente del token
//! es de mentira (no se spawnea `ant`) y el «modelo» es un servidor en 127.0.0.1.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use vasak_assistant_ipc::{BackendError, BoxFuture, BrokerRequest, BrokerResponse};

use super::*;
use crate::anthropic::AnthropicProvider;
use crate::backend::Provider;
use crate::keyring::ApiKey;
use crate::test_support::{
    api_server, capture_logs, client, local_selection, user_message, FakeServer, Reply,
};

const MODELS: &str = r#"{"data":[{"id":"claude-a"}]}"#;
const MESSAGE: &str = r#"{"content":[{"type":"text","text":"Hola, soy Lince."}]}"#;
const TOKEN: &str = "sk-ant-oat-TOKEN-DE-PRUEBA";

/// Una fuente de token fija que cuenta cuántas veces le preguntaron.
struct FakeTokens {
    token: Option<&'static str>,
    asked: AtomicUsize,
}

impl FakeTokens {
    fn new(token: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            token,
            asked: AtomicUsize::new(0),
        })
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl TokenSource for FakeTokens {
    fn access_token(&self) -> BoxFuture<'_, Option<ApiKey>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let token = self.token.and_then(|token| ApiKey::parse(token.as_bytes()));
        Box::pin(async move { token })
    }
}

fn state_for(
    backend: &str,
    server: &FakeServer,
    tokens: &Arc<FakeTokens>,
    auth_method: AuthMethod,
) -> State {
    // El broker decide el método por su config PROPIA (`selection.auth_method`), no
    // por el sobre (ver `State::backend`): por eso la selección se arma con el método
    // acá, y el `auth_method` que las pruebas pasan a `handle` queda sólo por compat.
    //
    // Con login web el token sólo se adjunta al host oficial de Anthropic (defensa en
    // profundidad; ver `oauth_host_allowed`): la selección usa ese host, resuelto al
    // servidor de mentira. Con clave, el loopback del servidor de mentira alcanza.
    if auth_method == AuthMethod::Oauth {
        return state_on_host("api.anthropic.com", server, tokens);
    }
    let mut selection = local_selection(backend, &server.url("/v1"), Some("claude-a"));
    selection.auth_method = auth_method;
    State::from_resolved(
        client(),
        Resolved::Ready {
            selection,
            allow_remote: false,
        },
    )
    .with_token_source(tokens.clone())
}

fn base_of(server: &FakeServer) -> String {
    crate::config::normalize_url(&server.url("/v1"))
        .unwrap()
        .to_string()
}

fn chat() -> BrokerRequest {
    BrokerRequest::Chat {
        messages: vec![user_message("hola")],
    }
}

fn header_of(server: &FakeServer, name: &str) -> Vec<Option<String>> {
    server
        .captured()
        .iter()
        .map(|pedido| pedido.header(name).map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn con_oauth_el_pedido_a_messages_lleva_bearer_y_no_x_api_key() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_for("anthropic", &server, &tokens, AuthMethod::Oauth);

    let response = state
        .handle(chat(), None, None, None, Some(AuthMethod::Oauth))
        .await;

    assert_eq!(
        response,
        BrokerResponse::Text(Ok("Hola, soy Lince.".into()))
    );
    let sent = server.captured();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/messages");
    assert_eq!(
        sent[0].header("authorization"),
        Some(&*format!("Bearer {TOKEN}"))
    );
    assert_eq!(sent[0].header("x-api-key"), None);
    assert_eq!(sent[0].header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(tokens.asked(), 1);
}

#[tokio::test]
async fn con_oauth_tambien_la_lista_de_modelos_sale_con_bearer() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_for("anthropic", &server, &tokens, AuthMethod::Oauth);

    state
        .handle(
            BrokerRequest::Models,
            None,
            None,
            None,
            Some(AuthMethod::Oauth),
        )
        .await;

    assert_eq!(
        header_of(&server, "authorization"),
        [Some(format!("Bearer {TOKEN}"))]
    );
    assert_eq!(header_of(&server, "x-api-key"), [None]);
}

#[tokio::test]
async fn con_oauth_una_clave_que_viaje_en_el_sobre_se_ignora() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_for("anthropic", &server, &tokens, AuthMethod::Oauth);

    state
        .handle(
            chat(),
            Some("sk-ant-del-sobre".into()),
            None,
            None,
            Some(AuthMethod::Oauth),
        )
        .await;

    let sent = &server.captured()[0];
    assert_eq!(
        sent.header("authorization"),
        Some(&*format!("Bearer {TOKEN}"))
    );
    assert_eq!(sent.header("x-api-key"), None);
}

#[tokio::test]
async fn con_api_key_el_pedido_sigue_con_x_api_key_y_sin_authorization() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_for("anthropic", &server, &tokens, AuthMethod::ApiKey);

    // Explícito y también `None` (un demonio viejo): las dos van por la clave.
    for auth_method in [Some(AuthMethod::ApiKey), None] {
        state
            .handle(
                chat(),
                Some("sk-ant-clave".into()),
                Some(base_of(&server)),
                None,
                auth_method,
            )
            .await;
    }

    assert_eq!(
        header_of(&server, "x-api-key"),
        [
            Some("sk-ant-clave".to_owned()),
            Some("sk-ant-clave".to_owned())
        ]
    );
    assert_eq!(header_of(&server, "authorization"), [None, None]);
    assert_eq!(
        tokens.asked(),
        0,
        "con clave no se consulta la fuente del token"
    );
}

#[tokio::test]
async fn el_login_web_no_cambia_como_se_le_habla_a_openai() {
    let server = FakeServer::start(|_| {
        Reply::json(r#"{"choices":[{"message":{"role":"assistant","content":"hola"}}]}"#)
    })
    .await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_for("openai", &server, &tokens, AuthMethod::ApiKey);

    state
        .handle(
            chat(),
            Some("sk-openai".into()),
            Some(base_of(&server)),
            None,
            Some(AuthMethod::Oauth),
        )
        .await;

    assert_eq!(
        header_of(&server, "authorization"),
        [Some("Bearer sk-openai".to_owned())]
    );
    assert_eq!(tokens.asked(), 0, "OpenAI no usa el token del login web");
}

#[tokio::test]
async fn con_oauth_y_sin_sesion_no_se_manda_el_pedido_y_se_informa_no_disponible() {
    let server = FakeServer::start(|_| Reply::status(401)).await;
    let tokens = FakeTokens::new(None);
    let state = state_for("anthropic", &server, &tokens, AuthMethod::Oauth);

    let response = state
        .handle(chat(), None, None, None, Some(AuthMethod::Oauth))
        .await;

    // En modo login web, sin token no se manda ningún pedido: se corta antes de
    // salir en vez de postear sin autorización sólo para cosechar un 401.
    assert!(
        server.captured().is_empty(),
        "no se debió mandar ningún pedido"
    );
    let BrokerResponse::Text(Err(BackendError::Unavailable(reason))) = response else {
        panic!("se esperaba «no disponible», llegó {response:?}");
    };
    assert!(reason.contains("ant auth login"), "{reason}");
}

#[tokio::test]
async fn el_token_no_aparece_en_el_error_ni_en_el_debug_ni_en_el_registro() {
    let (log, _guard) = capture_logs();
    for status in [401, 403, 500] {
        let server = FakeServer::start(move |_| Reply::status(status)).await;
        let tokens = FakeTokens::new(Some(TOKEN));
        let state = state_for("anthropic", &server, &tokens, AuthMethod::Oauth);

        let response = state
            .handle(
                chat(),
                None,
                Some(base_of(&server)),
                None,
                Some(AuthMethod::Oauth),
            )
            .await;

        assert!(
            matches!(&response, BrokerResponse::Text(Err(_))),
            "{status}: {response:?}"
        );
        let shown = format!("{response:?}");
        assert!(!shown.contains("TOKEN-DE-PRUEBA"), "{status}: {shown}");
    }
    assert!(!log.text().contains("TOKEN-DE-PRUEBA"), "{}", log.text());
}

#[test]
fn la_cabecera_del_token_va_marcada_como_sensible_y_no_sale_en_el_debug_del_pedido() {
    let request = AnthropicProvider
        .authorize(
            client().post("http://127.0.0.1:9/v1/messages"),
            Some(TOKEN),
            AuthMethod::Oauth,
        )
        .build()
        .unwrap();
    let shown = format!("{request:?}");
    assert!(!shown.contains("TOKEN-DE-PRUEBA"), "{shown}");
}

// ── El método lo decide la config del broker, no el sobre ────────────────────

#[tokio::test]
async fn un_sobre_que_dice_oauth_no_fuerza_el_bearer_si_la_config_del_broker_dice_api_key() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    // El provider.json del broker dice `api_key`.
    let state = state_for("anthropic", &server, &tokens, AuthMethod::ApiKey);

    // Con una clave en el sobre: va por `x-api-key`.
    state
        .handle(
            chat(),
            Some("sk-ant-clave".into()),
            Some(base_of(&server)),
            None,
            Some(AuthMethod::Oauth),
        )
        .await;
    // Sin clave: va sin credencial. En ningún caso se adjunta el token.
    state
        .handle(chat(), None, None, None, Some(AuthMethod::Oauth))
        .await;

    assert_eq!(
        header_of(&server, "x-api-key"),
        [Some("sk-ant-clave".to_owned()), None]
    );
    assert_eq!(header_of(&server, "authorization"), [None, None]);
    assert_eq!(
        tokens.asked(),
        0,
        "el sobre no puede hacer que se pida el token"
    );
}

#[tokio::test]
async fn con_oauth_en_la_config_del_broker_un_sobre_que_dice_clave_o_nada_no_lo_baja_a_x_api_key() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_for("anthropic", &server, &tokens, AuthMethod::Oauth);

    for auth_method in [None, Some(AuthMethod::ApiKey)] {
        state
            .handle(
                chat(),
                Some("sk-ant-del-sobre".into()),
                None,
                None,
                auth_method,
            )
            .await;
    }

    let bearer = Some(format!("Bearer {TOKEN}"));
    assert_eq!(
        header_of(&server, "authorization"),
        [bearer.clone(), bearer]
    );
    assert_eq!(header_of(&server, "x-api-key"), [None, None]);
}

// ── El token sólo va a api.anthropic.com o a un loopback ─────────────────────

/// Un estado Oauth cuya dirección es `host` (un nombre que el cliente resuelve al
/// servidor de mentira, así no se sale a la red de verdad).
fn state_on_host(host: &str, server: &FakeServer, tokens: &Arc<FakeTokens>) -> State {
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(host, server.addr)
        .build()
        .unwrap();
    let mut selection = local_selection("anthropic", &server.url("/v1"), Some("claude-a"));
    selection.url =
        crate::test_support::parse_url(&format!("http://{host}:{}/v1/", server.addr.port()));
    selection.auth_method = AuthMethod::Oauth;
    State::from_resolved(
        client,
        Resolved::Ready {
            selection,
            allow_remote: true,
        },
    )
    .with_token_source(tokens.clone())
}

#[tokio::test]
async fn con_oauth_y_un_host_remoto_que_no_es_anthropic_no_se_manda_el_pedido() {
    let server = FakeServer::start(|_| Reply::status(401)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_on_host("evil.example.com", &server, &tokens);

    let response = state.handle(chat(), None, None, None, None).await;

    // El host no es el de Anthropic: no se adjunta el token (defensa en
    // profundidad) y, al no haber credencial en modo login web, el pedido ni
    // siquiera sale: no se le lleva un request a un tercero.
    assert!(
        server.captured().is_empty(),
        "no se debió mandar ningún pedido a un host de terceros"
    );
    assert_eq!(tokens.asked(), 0, "no se debe ni pedir el token");
    let BrokerResponse::Text(Err(BackendError::Unavailable(reason))) = response else {
        panic!("se esperaba «no disponible», llegó {response:?}");
    };
    assert!(!reason.contains("TOKEN-DE-PRUEBA"), "{reason}");
}

#[tokio::test]
async fn con_oauth_y_un_host_loopback_no_se_manda_el_pedido_ni_se_pide_el_token() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    // El loopback del servidor de mentira, en modo login web: el token es sólo del
    // host oficial de Anthropic, tampoco la propia máquina lo recibe.
    let mut selection = local_selection("anthropic", &server.url("/v1"), Some("claude-a"));
    selection.auth_method = AuthMethod::Oauth;
    let state = State::from_resolved(
        client(),
        Resolved::Ready {
            selection,
            allow_remote: false,
        },
    )
    .with_token_source(tokens.clone());

    let response = state.handle(chat(), None, None, None, None).await;

    assert!(
        server.captured().is_empty(),
        "no se debió mandar ningún pedido a un loopback"
    );
    assert_eq!(tokens.asked(), 0, "no se debe ni pedir el token");
    let BrokerResponse::Text(Err(BackendError::Unavailable(reason))) = response else {
        panic!("se esperaba «no disponible», llegó {response:?}");
    };
    assert!(!reason.contains("TOKEN-DE-PRUEBA"), "{reason}");
}

#[tokio::test]
async fn con_oauth_y_el_host_oficial_de_anthropic_el_pedido_lleva_el_bearer() {
    let server = api_server("/v1/messages", MODELS, || Reply::json(MESSAGE)).await;
    let tokens = FakeTokens::new(Some(TOKEN));
    let state = state_on_host("api.anthropic.com", &server, &tokens);

    let response = state.handle(chat(), None, None, None, None).await;

    assert_eq!(
        response,
        BrokerResponse::Text(Ok("Hola, soy Lince.".into()))
    );
    assert_eq!(
        header_of(&server, "authorization"),
        [Some(format!("Bearer {TOKEN}"))]
    );
}

#[tokio::test]
async fn un_host_que_solo_se_parece_al_de_anthropic_no_recibe_el_bearer() {
    let server = FakeServer::start(|_| Reply::status(401)).await;
    for host in [
        "api.anthropic.com.evil.example.com",
        "evilapi.anthropic.com",
        "anthropic.com",
    ] {
        let tokens = FakeTokens::new(Some(TOKEN));
        let state = state_on_host(host, &server, &tokens);
        state.handle(chat(), None, None, None, None).await;
        assert_eq!(tokens.asked(), 0, "{host}");
    }
    assert!(server
        .captured()
        .iter()
        .all(|pedido| pedido.header("authorization").is_none()));
}
