//! Pruebas de la habilidad de diagnóstico, con una fuente de salud y un sink de
//! reportes de mentira: nada toca el bus de sistema ni el disco.

use std::future::{pending, ready};
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;
use serde_json::json;

use super::*;
use crate::memory::filter::REDACTED;
use crate::skills::MailChat;

// ── Las fuentes de mentira ──────────────────────────────────────────────────────

/// Una fuente con datos canónicos, o que falla a pedido. Anota con cuántos
/// `max` le pidieron los crashes.
struct FakeHealthSource {
    units: Vec<FailedUnit>,
    crashes: Vec<Crash>,
    summary: (u32, u32),
    fail: bool,
    probe_ok: bool,
    asked_max: AtomicU32,
}

impl FakeHealthSource {
    fn healthy() -> Self {
        Self {
            units: vec![
                FailedUnit {
                    unit: "nginx.service".into(),
                    active_state: "failed".into(),
                    sub_state: "failed".into(),
                    result: "exit-code".into(),
                    del_usuario: false,
                },
                FailedUnit {
                    unit: "foo.service".into(),
                    active_state: "failed".into(),
                    sub_state: "exited".into(),
                    result: "timeout".into(),
                    del_usuario: true,
                },
            ],
            crashes: vec![Crash {
                realtime_us: 1_700_000_000_123_456,
                unit_or_comm: "firefox".into(),
                signal: "SIGSEGV".into(),
                exe: "/usr/lib/firefox/firefox".into(),
            }],
            summary: (2, 7),
            fail: false,
            probe_ok: true,
            asked_max: AtomicU32::new(u32::MAX),
        }
    }

    fn failing() -> Self {
        Self {
            fail: true,
            probe_ok: false,
            ..Self::healthy()
        }
    }
}

impl SystemHealthSource for FakeHealthSource {
    fn failed_units(&self) -> BoxFuture<'_, Result<Vec<FailedUnit>, Error>> {
        Box::pin(async move {
            if self.fail {
                return Err(Error::Backend("servicio caído".into()));
            }
            Ok(self.units.clone())
        })
    }

    fn recent_crashes(&self, max: u32) -> BoxFuture<'_, Result<Vec<Crash>, Error>> {
        Box::pin(async move {
            self.asked_max.store(max, Ordering::SeqCst);
            if self.fail {
                return Err(Error::Backend("servicio caído".into()));
            }
            Ok(self.crashes.clone())
        })
    }

    fn summary(&self) -> BoxFuture<'_, Result<(u32, u32), Error>> {
        Box::pin(async move {
            if self.fail {
                return Err(Error::Backend("servicio caído".into()));
            }
            Ok(self.summary)
        })
    }

    fn probe(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.probe_ok })
    }
}

/// Un sink que captura lo entregado, o falla a pedido.
#[derive(Default)]
struct FakeSink {
    delivered: Mutex<Vec<String>>,
    fail: bool,
}

impl ReportSink for FakeSink {
    fn deliver(&self, report: String) -> BoxFuture<'_, Result<ReportReceipt, Error>> {
        Box::pin(async move {
            if self.fail {
                return Err(Error::Backend("disco lleno".into()));
            }
            self.delivered.lock().push(report);
            Ok(ReportReceipt {
                location: "/tmp/reporte.md".into(),
            })
        })
    }
}

// ── Ayudas ──────────────────────────────────────────────────────────────────────

fn ctx() -> SkillCtx {
    SkillCtx {
        conversation_id: "c1".into(),
    }
}

fn skill_with(
    source: FakeHealthSource,
    sink: Arc<FakeSink>,
) -> (DiagnosticsSkill, Arc<FakeHealthSource>) {
    let source = Arc::new(source);
    (DiagnosticsSkill::new(source.clone(), sink), source)
}

fn skill() -> (DiagnosticsSkill, Arc<FakeHealthSource>, Arc<FakeSink>) {
    let sink = Arc::new(FakeSink::default());
    let (skill, source) = skill_with(FakeHealthSource::healthy(), sink.clone());
    (skill, source, sink)
}

fn result_json(outcome: Result<ToolOutcome, Error>) -> Value {
    match outcome.expect("tenía que dar resultado") {
        ToolOutcome::Result(text) => serde_json::from_str(&text).unwrap(),
        ToolOutcome::Pending { .. } => {
            panic!("se esperaba un resultado, vino una acción pendiente")
        }
    }
}

fn expect_pending(
    outcome: Result<ToolOutcome, Error>,
) -> (PendingAction, crate::skills::SendAction) {
    match outcome.expect("tenía que dar una acción pendiente") {
        ToolOutcome::Pending { action, execute } => (action, execute),
        ToolOutcome::Result(_) => panic!("se esperaba una acción pendiente, vino un resultado"),
    }
}

async fn diagnose(skill: &DiagnosticsSkill, args: Value) -> Result<ToolOutcome, Error> {
    skill.call("diagnose_system", &args, &ctx()).await
}

async fn report(skill: &DiagnosticsSkill, args: Value) -> Result<ToolOutcome, Error> {
    skill.call("report_problem", &args, &ctx()).await
}

const SECRET: &str = "sk-proj1234abcd5678";

// ── diagnose_system ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn diagnose_system_devuelve_las_unidades_los_crashes_y_el_resumen() {
    let (skill, source, _) = skill();
    let value = result_json(diagnose(&skill, json!({})).await);
    assert_eq!(
        value["summary"],
        json!({"failed_units": 2, "recent_crashes": 7})
    );
    let expected_units: Vec<Value> = source.units.iter().map(failed_unit_json).collect();
    let expected_crashes: Vec<Value> = source.crashes.iter().map(crash_json).collect();
    assert_eq!(value["failed_units"], json!(expected_units));
    assert_eq!(value["crashes"], json!(expected_crashes));
    assert_eq!(value["failed_units"][0]["unit"], "nginx.service");
    assert_eq!(value["failed_units"][1]["user"], true);
    assert_eq!(value["crashes"][0]["exe"], "/usr/lib/firefox/firefox");
    assert_eq!(value["crashes"][0]["realtime_us"], 1_700_000_000_123_456u64);
}

#[tokio::test]
async fn diagnose_system_le_pasa_a_la_fuente_el_maximo_ya_recortado() {
    let (skill, source, _) = skill();
    diagnose(&skill, json!({})).await.unwrap();
    assert_eq!(source.asked_max.load(Ordering::SeqCst), 10);
    diagnose(&skill, json!({"max_crashes": 999})).await.unwrap();
    assert_eq!(source.asked_max.load(Ordering::SeqCst), 50);
    diagnose(&skill, json!({"max_crashes": 3})).await.unwrap();
    assert_eq!(source.asked_max.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn diagnose_system_con_un_maximo_que_no_es_numero_es_argumento_invalido() {
    let (skill, _, _) = skill();
    let outcome = diagnose(&skill, json!({"max_crashes": "muchos"})).await;
    assert!(matches!(outcome, Err(Error::InvalidArgs(_))));
}

#[tokio::test]
async fn diagnose_system_con_el_servicio_caido_da_error_de_backend_sin_panico() {
    let sink = Arc::new(FakeSink::default());
    let (skill, _) = skill_with(FakeHealthSource::failing(), sink);
    let outcome = diagnose(&skill, json!({})).await;
    assert!(matches!(outcome, Err(Error::Backend(_))));
}

#[tokio::test]
async fn una_herramienta_desconocida_es_argumento_invalido() {
    let (skill, _, _) = skill();
    let outcome = skill.call("borrar_todo", &json!({}), &ctx()).await;
    assert!(matches!(outcome, Err(Error::InvalidArgs(_))));
}

// ── parse_max_crashes ───────────────────────────────────────────────────────────

#[test]
fn max_crashes_sin_valor_o_nulo_usa_el_default_de_diez() {
    assert_eq!(DiagnosticsSkill::parse_max_crashes(&json!({})).unwrap(), 10);
    assert_eq!(
        DiagnosticsSkill::parse_max_crashes(&json!({"max_crashes": null})).unwrap(),
        10
    );
}

#[test]
fn max_crashes_se_recorta_a_cero_por_abajo_y_a_cincuenta_por_arriba() {
    let parse = |value: Value| DiagnosticsSkill::parse_max_crashes(&json!({"max_crashes": value}));
    assert_eq!(parse(json!(-5)).unwrap(), 0);
    assert_eq!(parse(json!(0)).unwrap(), 0);
    assert_eq!(parse(json!(1)).unwrap(), 1);
    assert_eq!(parse(json!(50)).unwrap(), 50);
    assert_eq!(parse(json!(51)).unwrap(), 50);
    assert_eq!(parse(json!(1_000_000)).unwrap(), 50);
}

#[test]
fn max_crashes_decimal_se_redondea_y_un_tipo_invalido_es_error() {
    let parse = |value: Value| DiagnosticsSkill::parse_max_crashes(&json!({"max_crashes": value}));
    assert_eq!(parse(json!(2.6)).unwrap(), 3);
    assert!(matches!(parse(json!("diez")), Err(Error::InvalidArgs(_))));
    assert!(matches!(parse(json!([1])), Err(Error::InvalidArgs(_))));
    assert!(matches!(parse(json!(true)), Err(Error::InvalidArgs(_))));
}

// ── report_problem ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn report_problem_pide_confirmacion_y_no_entrega_nada_antes() {
    let (skill, _, sink) = skill();
    let outcome = report(
        &skill,
        json!({"title": "nginx no levanta", "details": "falla al boot"}),
    )
    .await;
    let (action, _execute) = expect_pending(outcome);
    assert_eq!(action.kind, "report_problem");
    assert_eq!(action.conversation_id, "c1");
    assert!(action.summary.contains("nginx no levanta"));
    assert!(!action.id.is_empty());
    assert!(
        sink.delivered.lock().is_empty(),
        "sin confirmar no se entrega nada"
    );
}

#[tokio::test]
async fn al_confirmar_el_reporte_llega_al_sink_con_titulo_y_detalle() {
    let (skill, _, sink) = skill();
    let (_, execute) = expect_pending(
        report(
            &skill,
            json!({"title": "  nginx no levanta ", "details": " falla al boot "}),
        )
        .await,
    );
    execute().await.unwrap();
    let delivered = sink.delivered.lock();
    assert_eq!(delivered.len(), 1);
    assert_eq!(
        delivered[0],
        compose_report("nginx no levanta", "falla al boot")
    );
}

#[tokio::test]
async fn el_secreto_del_titulo_y_del_detalle_se_tacha_en_el_resumen_y_en_lo_entregado() {
    let (skill, _, sink) = skill();
    let args = json!({
        "title": format!("falla con la clave {SECRET}"),
        "details": format!("el token {SECRET} está en el log"),
    });
    let (action, execute) = expect_pending(report(&skill, args).await);
    assert!(
        !action.summary.contains(SECRET),
        "resumen: {}",
        action.summary
    );
    assert!(action.summary.contains(REDACTED));
    execute().await.unwrap();
    let delivered = sink.delivered.lock();
    assert!(
        !delivered[0].contains(SECRET),
        "entregado: {}",
        delivered[0]
    );
    assert_eq!(delivered[0].matches(REDACTED).count(), 2);
}

#[tokio::test]
async fn un_error_del_sink_al_confirmar_sube_como_error() {
    let sink = Arc::new(FakeSink {
        fail: true,
        ..FakeSink::default()
    });
    let (skill, _) = skill_with(FakeHealthSource::healthy(), sink);
    let (_, execute) = expect_pending(report(&skill, json!({"title": "algo"})).await);
    assert!(matches!(execute().await, Err(Error::Backend(_))));
}

#[tokio::test]
async fn report_problem_con_titulo_vacio_o_en_blanco_es_argumento_invalido() {
    let (skill, _, _) = skill();
    for title in ["", "   \n\t"] {
        let outcome = report(&skill, json!({"title": title})).await;
        assert!(
            matches!(outcome, Err(Error::InvalidArgs(_))),
            "título {title:?}"
        );
    }
}

#[tokio::test]
async fn report_problem_sin_titulo_o_con_detalle_que_no_es_texto_es_argumento_invalido() {
    let (skill, _, _) = skill();
    assert!(matches!(
        report(&skill, json!({})).await,
        Err(Error::InvalidArgs(_))
    ));
    assert!(matches!(
        report(&skill, json!({"title": "x", "details": 5})).await,
        Err(Error::InvalidArgs(_))
    ));
}

// ── compose_report ──────────────────────────────────────────────────────────────

#[test]
fn el_reporte_lleva_titulo_y_detalle_y_sin_detalle_no_deja_hueco() {
    assert_eq!(
        compose_report(" Título ", " detalle "),
        "# Reporte de problema\n\nTítulo\n\ndetalle\n"
    );
    assert_eq!(
        compose_report("Título", "  "),
        "# Reporte de problema\n\nTítulo\n"
    );
}

// ── Mapeo a JSON ────────────────────────────────────────────────────────────────

#[test]
fn el_json_de_una_unidad_y_de_un_crash_lleva_todos_sus_campos() {
    let source = FakeHealthSource::healthy();
    assert_eq!(
        failed_unit_json(&source.units[0]),
        json!({
            "unit": "nginx.service",
            "active_state": "failed",
            "sub_state": "failed",
            "result": "exit-code",
            "user": false,
        })
    );
    assert_eq!(
        crash_json(&source.crashes[0]),
        json!({
            "realtime_us": 1_700_000_000_123_456u64,
            "unit_or_comm": "firefox",
            "signal": "SIGSEGV",
            "exe": "/usr/lib/firefox/firefox",
        })
    );
}

// ── Capacidad ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn el_sondeo_da_true_con_el_servicio_y_false_si_falla() {
    let (ok, _, _) = skill();
    assert!(ok.probe().await);
    let (down, _) = skill_with(FakeHealthSource::failing(), Arc::new(FakeSink::default()));
    assert!(!down.probe().await);
}

#[test]
fn la_habilidad_declara_su_dominio_su_permiso_y_sus_dos_herramientas() {
    let (skill, _, _) = skill();
    assert_eq!(skill.domain(), DOMAIN_DIAGNOSTICS);
    assert_eq!(skill.permission(), PERMISSION_DIAGNOSTICS);
    let names: Vec<String> = skill.tools().into_iter().map(|def| def.name).collect();
    assert_eq!(names, ["diagnose_system", "report_problem"]);
}

// ── El gate de compartir con un remoto ──────────────────────────────────────────

#[test]
fn el_diagnostico_se_comparte_con_un_remoto_solo_si_el_flag_esta_prendido() {
    let apagado = MailChat::default();
    assert!(!apagado.shares_with_remote(DOMAIN_DIAGNOSTICS));
    let prendido = MailChat {
        share_diagnostics_with_remote: true,
        ..MailChat::default()
    };
    assert!(prendido.shares_with_remote(DOMAIN_DIAGNOSTICS));
}

#[test]
fn compartir_el_diagnostico_no_comparte_los_otros_dominios() {
    let chat = MailChat {
        share_diagnostics_with_remote: true,
        ..MailChat::default()
    };
    assert!(!chat.shares_with_remote(vasak_assistant_protocol::DOMAIN_MAIL));
    assert!(!chat.shares_with_remote(vasak_assistant_protocol::DOMAIN_STATUS));
    let otro = MailChat {
        share_status_with_remote: true,
        ..MailChat::default()
    };
    assert!(!otro.shares_with_remote(DOMAIN_DIAGNOSTICS));
}

// ── Plazo de las llamadas D-Bus ─────────────────────────────────────────────────

#[tokio::test]
async fn una_llamada_que_responde_devuelve_su_valor() {
    let value = call_with_timeout(Duration::from_secs(1), ready(Ok::<_, zbus::Error>(7u32))).await;
    assert_eq!(value.unwrap(), 7);
}

#[tokio::test]
async fn una_llamada_que_falla_se_traduce_a_error_de_backend() {
    let failure = ready(Err::<u32, _>(zbus::Error::Failure("boom".into())));
    match call_with_timeout(Duration::from_secs(1), failure).await {
        Err(Error::Backend(text)) => assert!(text.contains("boom"), "{text}"),
        other => panic!("se esperaba Backend, vino {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn una_llamada_que_no_responde_se_corta_por_plazo_en_vez_de_esperar_para_siempre() {
    let outcome = call_with_timeout(CALL_TIMEOUT, pending::<zbus::Result<u32>>()).await;
    match outcome {
        Err(Error::Backend(text)) => assert!(text.contains("a tiempo"), "{text}"),
        other => panic!("se esperaba Backend por plazo, vino {other:?}"),
    }
}
