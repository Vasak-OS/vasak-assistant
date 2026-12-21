//! El método de autenticación del proveedor (login web OAuth o clave): cómo se
//! lee de `provider.json` y cuándo `select_backend` lo respeta.

use vasak_assistant_ipc::config::{provider_from_json, select_backend, AuthMethod, Settings};

fn settings(backend: &str, url: &str, auth_method: AuthMethod) -> Settings {
    Settings {
        backend: Some(backend.into()),
        url: Some(url.into()),
        model: Some("m".into()),
        allow_remote: true,
        auth_method,
        ..Settings::default()
    }
}

#[test]
fn provider_json_con_oauth_se_lee_como_login_web() {
    let provider = provider_from_json(r#"{"backend":"anthropic","auth_method":"oauth"}"#).unwrap();
    assert_eq!(provider.auth_method, AuthMethod::Oauth);
}

#[test]
fn provider_json_con_api_key_se_lee_como_clave() {
    let provider =
        provider_from_json(r#"{"backend":"anthropic","auth_method":"api_key"}"#).unwrap();
    assert_eq!(provider.auth_method, AuthMethod::ApiKey);
}

#[test]
fn provider_json_sin_auth_method_queda_con_clave() {
    let provider = provider_from_json(r#"{"backend":"anthropic","model":"m"}"#).unwrap();
    assert_eq!(provider.auth_method, AuthMethod::ApiKey);
    assert_eq!(AuthMethod::default(), AuthMethod::ApiKey);
}

#[test]
fn provider_json_con_un_auth_method_desconocido_se_rechaza_sin_repetir_el_valor() {
    let error = provider_from_json(r#"{"auth_method":"magia-secreta"}"#).unwrap_err();
    assert!(!error.contains("magia-secreta"), "{error}");
}

#[test]
fn auth_method_se_serializa_en_snake_case() {
    assert_eq!(
        serde_json::to_string(&AuthMethod::Oauth).unwrap(),
        r#""oauth""#
    );
    assert_eq!(
        serde_json::to_string(&AuthMethod::ApiKey).unwrap(),
        r#""api_key""#
    );
}

#[test]
fn con_anthropic_la_seleccion_respeta_el_login_web() {
    let selection = select_backend(&settings(
        "anthropic",
        "https://api.anthropic.com/v1",
        AuthMethod::Oauth,
    ))
    .unwrap();
    assert_eq!(selection.auth_method, AuthMethod::Oauth);
}

#[test]
fn con_anthropic_sin_pedir_login_web_la_seleccion_usa_clave() {
    let selection = select_backend(&settings(
        "anthropic",
        "https://api.anthropic.com/v1",
        AuthMethod::ApiKey,
    ))
    .unwrap();
    assert_eq!(selection.auth_method, AuthMethod::ApiKey);
}

#[test]
fn con_openai_o_ollama_el_login_web_se_fuerza_a_clave() {
    for (backend, url) in [
        ("openai", "https://api.openai.com/v1"),
        ("ollama", "http://127.0.0.1:11434"),
    ] {
        let selection = select_backend(&settings(backend, url, AuthMethod::Oauth)).unwrap();
        assert_eq!(
            selection.auth_method,
            AuthMethod::ApiKey,
            "{backend} no tiene login web"
        );
    }
}
