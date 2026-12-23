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
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn el_probe_es_verdadero_si_el_binario_de_journalctl_existe_y_falso_si_no() {
    let _env = ENV_LOCK.lock().await;
    let s = skill(&FakeReader::ok(""), false, &[]);
    // Un binario que seguro existe: el propio ejecutable de prueba.
    std::env::set_var("VASAK_JOURNALCTL_BIN", std::env::current_exe().unwrap());
    assert!(s.probe().await);
    std::env::set_var("VASAK_JOURNALCTL_BIN", "/no/existe/journalctl-de-mentira");
    assert!(!s.probe().await);
    std::env::remove_var("VASAK_JOURNALCTL_BIN");
}

// ── Segunda ronda: allowlist obligatoria, MESSAGE en bytes, recorte por bytes ───

fn raw_entry(time: &str, message: Value) -> String {
    json!({
        "__REALTIME_TIMESTAMP": time,
        "PRIORITY": "3",
        "_SYSTEMD_UNIT": "demo.service",
        "MESSAGE": message,
    })
    .to_string()
}

#[tokio::test]
async fn con_lista_de_unidades_pedir_sin_unidad_es_invalid_args_y_no_lee() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &["sshd.service"]);
    assert_invalid(run(&s, json!({})).await);
    assert_invalid(run(&s, json!({"unit": ""})).await);
    assert_invalid(run(&s, json!({"unit": "   "})).await);
    assert_invalid(run(&s, json!({"unit": null})).await);
    assert_eq!(reader.calls(), 0);
    run(&s, json!({"unit": "sshd.service"})).await.unwrap();
    assert_eq!(reader.calls(), 1);
}

#[tokio::test]
async fn un_message_en_bytes_se_decodifica_a_texto() {
    let bytes: Vec<u8> = "caí con \u{1b}[31mrojo\u{1b}[0m".bytes().collect();
    let reader = FakeReader::ok(raw_entry("1", json!(bytes)));
    let out = result_json(run(&skill(&reader, false, &[]), json!({})).await);
    let message = out["entries"][0]["message"].as_str().unwrap();
    assert!(
        message.contains("caí con") && message.contains("rojo"),
        "{message}"
    );
}

#[tokio::test]
async fn un_message_en_bytes_con_utf8_invalido_se_decodifica_con_reemplazo() {
    let reader = FakeReader::ok(raw_entry("1", json!([104, 111, 255, 108, 97])));
    let out = result_json(run(&skill(&reader, false, &[]), json!({})).await);
    assert_eq!(out["entries"][0]["message"], "ho\u{fffd}la");
}

#[tokio::test]
async fn un_secreto_dentro_de_un_message_en_bytes_sale_redactado() {
    let token = format!("ghp_{}", "abcdefghijklmnop1234");
    let bytes: Vec<u8> = format!("usando {token} ahora").bytes().collect();
    let reader = FakeReader::ok(raw_entry("1", json!(bytes)));
    let text = match run(&skill(&reader, false, &[]), json!({})).await.unwrap() {
        ToolOutcome::Result(text) => text,
        _ => panic!("se esperaba un resultado"),
    };
    assert!(!text.contains(&token), "{text}");
    assert!(text.contains("«oculto»"));
}

#[tokio::test]
async fn un_message_ausente_o_de_otra_forma_sale_vacio() {
    let raw = format!(
        "{}\n{}",
        json!({"__REALTIME_TIMESTAMP": "1"}),
        raw_entry("2", json!(7))
    );
    let out = result_json(run(&skill(&FakeReader::ok(raw), false, &[]), json!({})).await);
    assert_eq!(out["entries"][0]["message"], "");
    assert_eq!(out["entries"][1]["message"], "");
}

#[tokio::test]
async fn al_recortar_por_bytes_se_conservan_las_mas_nuevas_en_orden_cronologico() {
    let big = "x".repeat(10 * 1024);
    // 20 entradas, de la más vieja (t=0) a la más nueva (t=19).
    let raw = (0..20)
        .map(|n| raw_entry(&n.to_string(), json!(format!("{n} {big}"))))
        .collect::<Vec<_>>()
        .join("\n");
    let out = result_json(
        run(
            &skill(&FakeReader::ok(raw), false, &[]),
            json!({"lines": 500}),
        )
        .await,
    );
    assert_eq!(out["truncated"], true);
    let times: Vec<u64> = out["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["time"].as_str().unwrap().parse().unwrap())
        .collect();
    assert!(!times.is_empty() && times.len() < 20);
    assert_eq!(
        *times.last().unwrap(),
        19,
        "la más nueva tiene que estar: {times:?}"
    );
    assert!(
        times.windows(2).all(|w| w[0] + 1 == w[1]),
        "orden cronológico y contiguo: {times:?}"
    );
}

#[tokio::test]
async fn al_recortar_por_lineas_se_conservan_las_mas_nuevas_y_se_marca_truncada() {
    let raw = (0..5)
        .map(|n| raw_entry(&n.to_string(), json!("m")))
        .collect::<Vec<_>>()
        .join("\n");
    let out = result_json(
        run(
            &skill(&FakeReader::ok(raw), false, &[]),
            json!({"lines": 2}),
        )
        .await,
    );
    assert_eq!(out["truncated"], true);
    let times: Vec<&str> = out["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["time"].as_str().unwrap())
        .collect();
    assert_eq!(times, ["3", "4"]);
}

#[tokio::test]
async fn lines_y_priority_aceptan_un_flotante_entero() {
    let reader = FakeReader::ok(entry("hola"));
    run(
        &skill(&reader, false, &[]),
        json!({"lines": 50.0, "priority": 3.0}),
    )
    .await
    .unwrap();
    let q = reader.last_query();
    assert_eq!((q.lines, q.priority), (50, Some(3)));
}

// ── El lector real, con un `journalctl` de mentira (VASAK_JOURNALCTL_BIN) ───────

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Una carpeta temporal que se borra sola.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("vasak-journalctl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// Un `journalctl` de mentira con ese cuerpo de shell; devuelve su ruta.
    fn fake_journalctl(&self, body: &str) -> PathBuf {
        let path = self.0.join("journalctl");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Apunta `VASAK_JOURNALCTL_BIN` a `bin` mientras dure la prueba, con el candado
/// tomado, y lo devuelve a lo que era.
struct EnvGuard {
    old: Option<std::ffi::OsString>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

async fn use_journalctl(bin: &Path) -> EnvGuard {
    let lock = ENV_LOCK.lock().await;
    let old = std::env::var_os(JOURNALCTL_BIN_ENV);
    std::env::set_var(JOURNALCTL_BIN_ENV, bin);
    EnvGuard { old, _lock: lock }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.old.take() {
            Some(value) => std::env::set_var(JOURNALCTL_BIN_ENV, value),
            None => std::env::remove_var(JOURNALCTL_BIN_ENV),
        }
    }
}

fn query(scope: LogScope) -> LogQuery {
    LogQuery {
        scope,
        unit: Some("sshd.service".into()),
        priority: Some(4),
        since: "-2h".into(),
        lines: 42,
    }
}

#[tokio::test]
async fn el_lector_real_devuelve_el_stdout_del_journalctl() {
    let scratch = Scratch::new();
    let bin = scratch.fake_journalctl(r#"printf '%s\n' '{"MESSAGE":"hola"}'"#);
    let _env = use_journalctl(&bin).await;
    let raw = JournalctlReader::new()
        .read(&query(LogScope::User))
        .await
        .unwrap();
    assert_eq!(raw.trim(), r#"{"MESSAGE":"hola"}"#);
}

#[tokio::test]
async fn el_lector_real_arma_la_linea_de_comandos_con_los_valores_validados() {
    let scratch = Scratch::new();
    // El script devuelve sus propios argumentos, uno por línea.
    let bin = scratch.fake_journalctl(r#"for a in "$@"; do printf '%s\n' "$a"; done"#);
    let _env = use_journalctl(&bin).await;
    let reader = JournalctlReader::new();
    let user = reader.read(&query(LogScope::User)).await.unwrap();
    assert_eq!(
        user.lines().collect::<Vec<_>>(),
        [
            "--user",
            "-o",
            "json",
            // Se pide una línea de más que `query.lines` (42) para detectar el
            // recorte por cantidad: ver `run_journalctl`.
            "-n",
            "43",
            "--since=-2h",
            "--priority=4",
            "-u",
            "sshd.service"
        ]
    );
    let system = reader.read(&query(LogScope::System)).await.unwrap();
    assert_eq!(system.lines().next(), Some("--system"));
}

#[tokio::test]
async fn el_lector_real_omite_unidad_y_prioridad_si_no_se_pidieron() {
    let scratch = Scratch::new();
    let bin = scratch.fake_journalctl(r#"for a in "$@"; do printf '%s\n' "$a"; done"#);
    let _env = use_journalctl(&bin).await;
    let mut q = query(LogScope::User);
    q.unit = None;
    q.priority = None;
    let out = JournalctlReader::new().read(&q).await.unwrap();
    let args: Vec<&str> = out.lines().collect();
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("--priority") || *a == "-u"),
        "{out}"
    );
}

#[tokio::test]
async fn el_lector_real_corre_con_el_entorno_vaciado_y_un_path_acotado() {
    let scratch = Scratch::new();
    let bin = scratch
        .fake_journalctl(r#"printf 'PATH=%s\nSECRETO=%s\n' "$PATH" "$VASAK_SECRETO_DE_PRUEBA""#);
    let _env = use_journalctl(&bin).await;
    std::env::set_var("VASAK_SECRETO_DE_PRUEBA", "no-deberia-verse");
    let out = JournalctlReader::new().read(&query(LogScope::User)).await;
    std::env::remove_var("VASAK_SECRETO_DE_PRUEBA");
    let out = out.unwrap();
    assert!(out.contains("PATH=/usr/bin:/bin"), "{out}");
    assert!(
        out.contains("SECRETO=\n") || out.trim_end().ends_with("SECRETO="),
        "{out}"
    );
    assert!(!out.contains("no-deberia-verse"));
}

#[tokio::test]
async fn el_lector_real_con_salida_distinta_de_cero_es_no_disponible() {
    let scratch = Scratch::new();
    let bin = scratch.fake_journalctl("echo 'Permission denied' >&2\nexit 1");
    let _env = use_journalctl(&bin).await;
    let result = JournalctlReader::new().read(&query(LogScope::System)).await;
    assert!(
        matches!(result, Err(JournalError::Unavailable)),
        "{result:?}"
    );
}

#[tokio::test]
async fn el_lector_real_con_un_binario_inexistente_es_no_disponible() {
    let scratch = Scratch::new();
    let _env = use_journalctl(&scratch.0.join("no-existe")).await;
    let result = JournalctlReader::new().read(&query(LogScope::User)).await;
    assert!(
        matches!(result, Err(JournalError::Unavailable)),
        "{result:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn el_lector_real_que_no_responde_a_tiempo_falla_con_su_motivo() {
    let scratch = Scratch::new();
    let bin = scratch.fake_journalctl("sleep 30");
    let _env = use_journalctl(&bin).await;
    let start = tokio::time::Instant::now();
    let result = JournalctlReader::new().read(&query(LogScope::User)).await;
    assert_eq!(
        start.elapsed(),
        SPAWN_TIMEOUT,
        "el plazo es el de SPAWN_TIMEOUT"
    );
    assert!(
        matches!(result, Err(JournalError::Failed(ref why)) if why.contains("a tiempo")),
        "{result:?}"
    );
}

#[tokio::test]
async fn la_habilidad_de_punta_a_punta_con_el_lector_real_devuelve_entradas_redactadas() {
    let scratch = Scratch::new();
    let token = format!("ghp_{}", "abcdefghijklmnop1234");
    let line = raw_entry("5", json!(format!("token {token}")));
    let bin = scratch.fake_journalctl(&format!("printf '%s\\n' '{line}'"));
    let _env = use_journalctl(&bin).await;
    let s = LogsSkill::new(Arc::new(JournalctlReader::new()), false, vec![]);
    let text = match run(&s, json!({})).await.unwrap() {
        ToolOutcome::Result(text) => text,
        _ => panic!("se esperaba un resultado"),
    };
    assert!(
        !text.contains(&token) && text.contains("«oculto»"),
        "{text}"
    );
}

#[tokio::test]
async fn el_recorte_por_bytes_prefiere_las_nuevas_aunque_las_viejas_sean_mas_chicas() {
    let big = "x".repeat(10 * 1024);
    // Las 10 más viejas son chicas y las 10 más nuevas, grandes: leyendo desde el
    // principio entrarían las chicas y se pasaría del tope.
    let raw = (0..20)
        .map(|n| {
            let message = if n < 10 {
                "m".into()
            } else {
                format!("{n} {big}")
            };
            raw_entry(&n.to_string(), json!(message))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let out = result_json(
        run(
            &skill(&FakeReader::ok(raw), false, &[]),
            json!({"lines": 500}),
        )
        .await,
    );
    assert_eq!(out["truncated"], true);
    let entries = out["entries"].as_array().unwrap();
    let total: usize = entries.iter().map(|e| e.to_string().len()).sum();
    assert!(total <= MAX_OUTPUT_BYTES, "{total}");
    assert_eq!(entries.last().unwrap()["time"], "19");
    assert_eq!(entries.first().unwrap()["time"], "14", "{}", entries.len());
}

// ── Tercera ronda: truncado por cantidad y curado de unidades y entradas ────────

/// Un `journalctl` de mentira que se porta como el real con `-n N`: de las diez
/// entradas del journal devuelve las **últimas N**, en orden cronológico.
fn journal_with_ten_entries(scratch: &Scratch) -> PathBuf {
    scratch.fake_journalctl(
        r#"n=10
while [ $# -gt 0 ]; do
  if [ "$1" = "-n" ]; then n=$2; fi
  shift
done
seq 1 10 | tail -n "$n" | while read -r i; do
  printf '{"__REALTIME_TIMESTAMP":"%s","MESSAGE":"m%s"}\n' "$i" "$i"
done"#,
    )
}

#[tokio::test]
async fn con_mas_entradas_que_las_pedidas_se_devuelven_las_pedidas_y_se_marca_truncada() {
    let scratch = Scratch::new();
    let bin = journal_with_ten_entries(&scratch);
    let _env = use_journalctl(&bin).await;
    let s = LogsSkill::new(Arc::new(JournalctlReader::new()), false, vec![]);
    let out = result_json(run(&s, json!({"lines": 3})).await);
    assert_eq!(out["truncated"], true, "había 10 y se pidieron 3");
    let times: Vec<&str> = out["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["time"].as_str().unwrap())
        .collect();
    assert_eq!(
        times,
        ["8", "9", "10"],
        "las más nuevas, en orden cronológico"
    );
}

#[tokio::test]
async fn con_exactamente_las_entradas_pedidas_no_se_marca_truncada() {
    let scratch = Scratch::new();
    let bin = journal_with_ten_entries(&scratch);
    let _env = use_journalctl(&bin).await;
    let s = LogsSkill::new(Arc::new(JournalctlReader::new()), false, vec![]);
    let out = result_json(run(&s, json!({"lines": 10})).await);
    assert_eq!(out["truncated"], false, "había justo 10 y se pidieron 10");
    assert_eq!(out["entries"].as_array().unwrap().len(), 10);
}

#[tokio::test]
async fn si_el_lector_devuelve_una_de_mas_se_descarta_la_mas_vieja_y_se_marca_truncada() {
    let raw = (1..=4)
        .map(|n| raw_entry(&n.to_string(), json!(format!("m{n}"))))
        .collect::<Vec<_>>()
        .join("\n");
    let reader = FakeReader::ok(raw);
    let out = result_json(run(&skill(&reader, false, &[]), json!({"lines": 3})).await);
    assert_eq!(out["truncated"], true);
    let times: Vec<&str> = out["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["time"].as_str().unwrap())
        .collect();
    assert_eq!(times, ["2", "3", "4"]);
}

#[tokio::test]
async fn las_unidades_con_dos_puntos_y_escapes_de_systemd_se_aceptan() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    for unit in [
        r"dev-disk-by\x2duuid-1234-ABCD.device",
        "foo:bar.service",
        r"systemd-fsck@dev-disk-by\x2dlabel-EFI.service",
    ] {
        run(&s, json!({"unit": unit})).await.unwrap();
        assert_eq!(reader.last_query().unit.as_deref(), Some(unit));
    }
}

#[tokio::test]
async fn ampliar_los_caracteres_de_unidad_no_deja_pasar_lo_peligroso() {
    let reader = FakeReader::ok(entry("hola"));
    let s = skill(&reader, false, &[]);
    for unit in [
        "-x",
        "--output=export",
        "a b",
        "a;b",
        "a/b",
        "a\nb",
        r"\x2d",
    ] {
        assert_invalid(run(&s, json!({"unit": unit})).await);
    }
    assert_eq!(reader.calls(), 0);
}

#[tokio::test]
async fn el_campo_unit_usa_la_unidad_de_usuario_si_no_hay_unidad_de_sistema() {
    let raw = json!({
        "__REALTIME_TIMESTAMP": "1",
        "PRIORITY": "6",
        "_SYSTEMD_USER_UNIT": "pipewire.service",
        "SYSLOG_IDENTIFIER": "otro",
        "MESSAGE": "listo",
    })
    .to_string();
    let out = result_json(run(&skill(&FakeReader::ok(raw), false, &[]), json!({})).await);
    assert_eq!(out["entries"][0]["unit"], "pipewire.service");
}

#[tokio::test]
async fn un_message_repetido_conserva_todo_el_texto_unido_por_saltos_de_linea() {
    let raw = raw_entry("1", json!(["primera", "segunda"]));
    let out = result_json(run(&skill(&FakeReader::ok(raw), false, &[]), json!({})).await);
    assert_eq!(out["entries"][0]["message"], "primera\nsegunda");
}

#[tokio::test]
async fn un_message_omitido_por_tamano_se_marca_en_vez_de_quedar_vacio() {
    let raw = raw_entry("1", Value::Null);
    let out = result_json(run(&skill(&FakeReader::ok(raw), false, &[]), json!({})).await);
    assert_eq!(out["entries"][0]["message"], "«mensaje omitido por tamaño»");
}

#[test]
fn el_scope_system_se_detecta_con_espacios_y_un_account_id_no_lo_pisa() {
    assert!(scope_is_system(&json!({"scope": "system"})));
    assert!(scope_is_system(&json!({"scope": " system "})));
    assert!(scope_is_system(
        &json!({"scope": " system ", "account_id": "otra-cuenta"})
    ));
}

#[test]
fn un_scope_de_usuario_invalido_o_ausente_no_cuenta_como_sistema() {
    for args in [
        json!({}),
        json!({"scope": "user"}),
        json!({"scope": "root"}),
        json!({"scope": 7}),
        json!({"scope": null}),
        json!({"account_id": "x"}),
    ] {
        assert!(!scope_is_system(&args), "{args}");
    }
}

#[tokio::test]
async fn la_unidad_de_sistema_gana_sobre_la_de_usuario_y_el_identificador() {
    let raw = json!({
        "__REALTIME_TIMESTAMP": "1",
        "PRIORITY": "6",
        "_SYSTEMD_UNIT": "sistema.service",
        "_SYSTEMD_USER_UNIT": "usuario.service",
        "SYSLOG_IDENTIFIER": "otro",
        "MESSAGE": "listo",
    })
    .to_string();
    let out = result_json(run(&skill(&FakeReader::ok(raw), false, &[]), json!({})).await);
    assert_eq!(out["entries"][0]["unit"], "sistema.service");
}
