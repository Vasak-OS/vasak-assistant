//! Pruebas de la habilidad de logs, con un lector de journal de mentira: nada
//! spawnea `journalctl` ni toca el journal real.

use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;

use super::*;

/// Un lector de mentira: devuelve lo que se le configuró y anota cada consulta.
struct FakeReader {
    reply: Mutex<Result<String, JournalError>>,
    queries: Mutex<Vec<LogQuery>>,
    calls: AtomicUsize,
}

impl FakeReader {
    fn with(reply: Result<String, JournalError>) -> Arc<Self> {
        Arc::new(Self {
            reply: Mutex::new(reply),
            queries: Mutex::default(),
            calls: AtomicUsize::new(0),
        })
    }

    fn ok(raw: impl Into<String>) -> Arc<Self> {
        Self::with(Ok(raw.into()))
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn last_query(&self) -> LogQuery {
        self.queries.lock().last().cloned().expect("sin consultas")
    }
}

impl JournalReader for FakeReader {
    fn read<'a>(&'a self, query: &'a LogQuery) -> BoxFuture<'a, Result<String, JournalError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.queries.lock().push(query.clone());
        let reply = match &*self.reply.lock() {
            Ok(raw) => Ok(raw.clone()),
            Err(JournalError::Unavailable) => Err(JournalError::Unavailable),
            Err(JournalError::Failed(why)) => Err(JournalError::Failed(why.clone())),
        };
        Box::pin(async move { reply })
    }
}

fn entry(message: &str) -> String {
    json!({
        "__REALTIME_TIMESTAMP": "1700000000000000",
        "PRIORITY": "3",
        "_SYSTEMD_UNIT": "demo.service",
        "MESSAGE": message,
    })
    .to_string()
}

fn skill(reader: &Arc<FakeReader>, allow_system: bool, units: &[&str]) -> LogsSkill {
    LogsSkill::new(
        reader.clone(),
        allow_system,
        units.iter().map(|u| (*u).to_owned()).collect(),
    )
}

fn ctx() -> SkillCtx {
    SkillCtx {
        conversation_id: "c1".into(),
    }
}

async fn run(skill: &LogsSkill, args: Value) -> Result<ToolOutcome, Error> {
    skill.call("read_logs", &args, &ctx()).await
}

fn result_json(outcome: Result<ToolOutcome, Error>) -> Value {
    match outcome.expect("tenía que dar resultado") {
        ToolOutcome::Result(text) => serde_json::from_str(&text).unwrap(),
        _ => panic!("se esperaba un resultado"),
    }
}

fn backend_text(outcome: Result<ToolOutcome, Error>) -> String {
    match outcome {
        Err(Error::Backend(text)) => text,
        Err(other) => panic!("se esperaba Backend, vino {other:?}"),
        Ok(_) => panic!("se esperaba un error"),
    }
}

fn assert_invalid(outcome: Result<ToolOutcome, Error>) {
    match outcome {
        Err(Error::InvalidArgs(_)) => {}
        Err(other) => panic!("se esperaba InvalidArgs, vino {other:?}"),
        Ok(_) => panic!("se esperaba InvalidArgs"),
    }
}

// ── Topes ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn las_lineas_pedidas_de_mas_se_recortan_al_tope_antes_de_llegar_al_lector() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    run(&s, json!({"lines": 100000})).await.unwrap();
    assert_eq!(reader.last_query().lines, MAX_LINES);
    run(&s, json!({"lines": -5})).await.unwrap();
    assert_eq!(reader.last_query().lines, 1);
}

#[tokio::test]
async fn sin_argumentos_se_usan_los_valores_por_omision() {
    let reader = FakeReader::ok(entry("hola"));
    run(&skill(&reader, false, &[]), json!({})).await.unwrap();
    let q = reader.last_query();
    assert_eq!(q.scope, LogScope::User);
    assert_eq!(q.lines, DEFAULT_LINES);
    assert_eq!(q.since, DEFAULT_SINCE);
    assert_eq!(q.unit, None);
    assert_eq!(q.priority, None);
}

#[tokio::test]
async fn un_since_mas_atras_del_tope_se_rechaza_y_no_se_lee_el_journal() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    for since in ["-8d", "-169h", "-10081m", "-99999d"] {
        assert_invalid(run(&s, json!({"since": since})).await);
    }
    assert_eq!(reader.calls(), 0);
    for since in ["-7d", "-168h", "-10080m"] {
        run(&s, json!({"since": since})).await.unwrap();
        assert_eq!(reader.last_query().since, since);
    }
}

#[tokio::test]
async fn un_since_con_forma_libre_se_rechaza() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    // Una fecha absoluta (ISO) también se rechaza: saltearía el tope de 7 días.
    for since in [
        "yesterday",
        "-1h; rm -rf /",
        "--output=x",
        "1h",
        "-1w",
        "2026-01-02",
        "2026-01-02 10:30",
    ] {
        assert_invalid(run(&s, json!({"since": since})).await);
    }
    assert_invalid(run(&s, json!({"since": 5})).await);
    assert_eq!(reader.calls(), 0);
}

#[tokio::test]
async fn la_salida_que_pasa_el_tope_de_bytes_se_corta_y_se_marca_truncada() {
    let big = "x".repeat(10 * 1024);
    let raw = (0..20).map(|_| entry(&big)).collect::<Vec<_>>().join("\n");
    let reader = FakeReader::ok(raw);
    let s = skill(&reader, false, &[]);
    let out = result_json(run(&s, json!({"lines": 500})).await);
    assert_eq!(out["truncated"], true);
    let entries = out["entries"].as_array().unwrap();
    assert!(!entries.is_empty() && entries.len() < 20);
    let total: usize = entries.iter().map(|e| e.to_string().len()).sum();
    assert!(total <= MAX_OUTPUT_BYTES, "{total}");
}

#[tokio::test]
async fn la_salida_chica_no_se_marca_truncada() {
    let reader = FakeReader::ok(format!("{}\n{}", entry("a"), entry("b")));
    let out = result_json(run(&skill(&reader, false, &[]), json!({})).await);
    assert_eq!(out["truncated"], false);
    assert_eq!(out["entries"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn las_lineas_que_no_son_json_se_ignoran() {
    let raw = format!("basura\n{}\n{{no json\n", entry("buena"));
    let reader = FakeReader::ok(raw);
    let out = result_json(run(&skill(&reader, false, &[]), json!({})).await);
    let entries = out["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["message"], "buena");
}

#[tokio::test]
async fn solo_se_devuelven_los_campos_curados() {
    let raw = json!({
        "__REALTIME_TIMESTAMP": "1",
        "PRIORITY": "4",
        "SYSLOG_IDENTIFIER": "sshd",
        "MESSAGE": "listo",
        "_HOSTNAME": "mi-maquina",
        "_MACHINE_ID": "abc",
    })
    .to_string();
    let reader = FakeReader::ok(raw);
    let out = result_json(run(&skill(&reader, false, &[]), json!({})).await);
    let e = &out["entries"][0];
    assert_eq!(
        e["unit"], "sshd",
        "sin _SYSTEMD_UNIT cae en SYSLOG_IDENTIFIER"
    );
    assert_eq!(e["priority"], "4");
    assert!(e.get("_HOSTNAME").is_none() && e.get("_MACHINE_ID").is_none());
}

// ── Redacción ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn los_secretos_del_mensaje_salen_redactados_y_lo_benigno_queda_intacto() {
    // Armados en tiempo de ejecución: un literal con forma de token lo marca el
    // análisis de secretos.
    let sk = format!("sk-{}", "proj1234abcd5678");
    let ghp = format!("ghp_{}", "abcdefghijklmnop1234");
    let bearer = format!("Bearer {}", "abcdef123456");
    let url = format!("postgres://{}:{}@db.local/app", "usuario", "clave123");
    let card = "4111 1111 1111 1111";
    let secrets = [
        sk.as_str(),
        ghp.as_str(),
        bearer.as_str(),
        url.as_str(),
        card,
    ];
    let raw = secrets
        .iter()
        .map(|secret| entry(&format!("fallo con {secret} al conectar")))
        .chain([entry("abrí /var/log/x el 2026-01-02 desde 192.168.1.1")])
        .collect::<Vec<_>>()
        .join("\n");
    let reader = FakeReader::ok(raw);
    let text = match run(&skill(&reader, false, &[]), json!({})).await.unwrap() {
        ToolOutcome::Result(text) => text,
        _ => panic!("se esperaba un resultado"),
    };
    for secret in [&sk, &ghp, "abcdef123456", "clave123", card] {
        assert!(!text.contains(secret), "se coló {secret}: {text}");
    }
    assert!(text.contains("«oculto»"));
    assert!(text.contains("abrí /var/log/x el 2026-01-02 desde 192.168.1.1"));
}

// ── Gate de sistema y degradación ───────────────────────────────────────────────

#[tokio::test]
async fn el_journal_de_sistema_sin_habilitar_no_se_concede_y_no_se_lee() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    let text = backend_text(run(&s, json!({"scope": "system"})).await);
    assert!(text.contains("no están habilitados"), "{text}");
    assert_eq!(reader.calls(), 0, "el lector no tenía que llamarse");
}

#[tokio::test]
async fn el_journal_de_sistema_habilitado_devuelve_entradas() {
    let reader = FakeReader::ok(entry("arrancó"));
    let s = skill(&reader, true, &[]);
    let out = result_json(run(&s, json!({"scope": "system"})).await);
    assert_eq!(out["entries"][0]["message"], "arrancó");
    assert_eq!(reader.last_query().scope, LogScope::System);
}

#[tokio::test]
async fn el_journal_de_usuario_funciona_sin_habilitar_el_de_sistema() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    let out = result_json(run(&s, json!({"scope": "user"})).await);
    assert_eq!(out["entries"].as_array().unwrap().len(), 1);
    assert_eq!(reader.last_query().scope, LogScope::User);
}

#[tokio::test]
async fn sin_acceso_real_al_journal_de_sistema_se_ve_no_disponible_y_distinto_de_no_concedido() {
    let denied = backend_text(
        run(
            &skill(&FakeReader::ok(""), false, &[]),
            json!({"scope": "system"}),
        )
        .await,
    );
    let eperm = backend_text(
        run(
            &skill(&FakeReader::with(Err(JournalError::Unavailable)), true, &[]),
            json!({"scope": "system"}),
        )
        .await,
    );
    let empty = backend_text(
        run(
            &skill(&FakeReader::ok("\n  \n"), true, &[]),
            json!({"scope": "system"}),
        )
        .await,
    );
    assert!(eperm.contains("no están disponibles"), "{eperm}");
    assert_eq!(eperm, empty);
    assert_ne!(eperm, denied);
}

#[tokio::test]
async fn una_salida_vacia_del_journal_de_usuario_es_legitima() {
    let reader = FakeReader::ok("");
    let out = result_json(run(&skill(&reader, false, &[]), json!({})).await);
    assert_eq!(out["entries"].as_array().unwrap().len(), 0);
    assert_eq!(out["truncated"], false);
}

#[tokio::test]
async fn un_journalctl_que_no_esta_en_el_usuario_se_ve_no_disponible() {
    let reader = FakeReader::with(Err(JournalError::Unavailable));
    let text = backend_text(run(&skill(&reader, false, &[]), json!({})).await);
    assert!(text.contains("no están disponibles"), "{text}");
}

#[tokio::test]
async fn un_journalctl_que_tarda_de_mas_informa_el_motivo() {
    let reader = FakeReader::with(Err(JournalError::Failed("tardó".into())));
    let text = backend_text(run(&skill(&reader, false, &[]), json!({})).await);
    assert!(text.contains("tardó"), "{text}");
}

// ── Unidades ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn con_lista_de_unidades_una_fuera_de_ella_se_rechaza() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &["sshd.service"]);
    assert_invalid(run(&s, json!({"unit": "cron.service"})).await);
    assert_eq!(reader.calls(), 0);
    run(&s, json!({"unit": "sshd.service"})).await.unwrap();
    assert_eq!(reader.last_query().unit.as_deref(), Some("sshd.service"));
}

#[tokio::test]
async fn una_unidad_que_empieza_con_guion_o_con_caracteres_raros_se_rechaza() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    for unit in [
        "--output=export",
        "-x",
        "a b",
        "a;b",
        "a/b",
        "$(id)",
        "a\nb",
    ] {
        assert_invalid(run(&s, json!({"unit": unit})).await);
    }
    assert_invalid(run(&s, json!({"unit": 7})).await);
    assert_eq!(reader.calls(), 0);
}

#[tokio::test]
async fn sin_lista_de_unidades_una_valida_pasa_y_una_vacia_no_filtra() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    run(&s, json!({"unit": "NetworkManager.service"}))
        .await
        .unwrap();
    assert_eq!(
        reader.last_query().unit.as_deref(),
        Some("NetworkManager.service")
    );
    run(&s, json!({"unit": "user@1000.service"})).await.unwrap();
    run(&s, json!({"unit": "  "})).await.unwrap();
    assert_eq!(reader.last_query().unit, None);
}

// ── Prioridad y alcance ─────────────────────────────────────────────────────────

#[tokio::test]
async fn la_prioridad_fuera_de_rango_se_recorta() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    run(&s, json!({"priority": 99})).await.unwrap();
    assert_eq!(reader.last_query().priority, Some(7));
    run(&s, json!({"priority": -3})).await.unwrap();
    assert_eq!(reader.last_query().priority, Some(0));
    run(&s, json!({"priority": 4})).await.unwrap();
    assert_eq!(reader.last_query().priority, Some(4));
    assert_invalid(run(&s, json!({"priority": "alta"})).await);
}

#[tokio::test]
async fn un_alcance_invalido_es_invalid_args_y_no_lee() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, true, &[]);
    assert_invalid(run(&s, json!({"scope": "all"})).await);
    assert_invalid(run(&s, json!({"scope": 1})).await);
    assert_eq!(reader.calls(), 0);
}

#[tokio::test]
async fn una_herramienta_desconocida_es_invalid_args() {
    let reader = FakeReader::ok("");
    let s = skill(&reader, false, &[]);
    assert_invalid(s.call("borrar_logs", &json!({}), &ctx()).await);
}

// ── Metadatos y probe ───────────────────────────────────────────────────────────

#[test]
fn la_habilidad_declara_su_dominio_su_permiso_y_una_sola_herramienta() {
    let s = skill(&FakeReader::ok(""), false, &[]);
    assert_eq!(s.domain(), DOMAIN_LOGS);
    assert_eq!(s.permission(), PERMISSION_LOGS);
    let tools = s.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "read_logs");
}

/// `probe` ya no pasa por el lector (no spawnea): sólo mira que el binario de
/// `journalctl` exista. Se pisa con `VASAK_JOURNALCTL_BIN`, que es del proceso
/// entero; este candado serializa a quien lo toca.
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[tokio::test]
async fn el_probe_es_verdadero_si_el_binario_de_journalctl_existe_y_falso_si_no() {
    let _env = ENV_LOCK.lock();
    let s = skill(&FakeReader::ok(""), false, &[]);
    // Un binario que seguro existe: el propio ejecutable de prueba.
    std::env::set_var("VASAK_JOURNALCTL_BIN", std::env::current_exe().unwrap());
    assert!(s.probe().await);
    std::env::set_var("VASAK_JOURNALCTL_BIN", "/no/existe/journalctl-de-mentira");
    assert!(!s.probe().await);
    std::env::remove_var("VASAK_JOURNALCTL_BIN");
}
