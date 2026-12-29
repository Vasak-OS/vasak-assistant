//! La habilidad de diagnóstico del sistema: que Lince lea la **salud de la
//! máquina** —las unidades de systemd que fallaron y los crashes recientes
//! (coredumps)— para ayudar a diagnosticar un problema, y arme un reporte del
//! problema para guardarlo.
//!
//! A diferencia de la habilidad de estado (`system`), que lee `/proc` y `/sys`
//! directo, el diagnóstico le habla por D-Bus al servicio `vasak-system-health`
//! (bus de **sistema**), que es el dueño de esos datos de la máquina. Como el
//! correo, el calendario y los contactos, la fuente va detrás de un rasgo
//! ([`SystemHealthSource`]) para que las pruebas pongan una de mentira sin tocar
//! el bus ni el servicio; la real ([`DbusHealthSource`]) envuelve el
//! `SystemHealthProxy` del contrato.
//!
//! El reporte del problema es una acción con efecto —escribe un archivo—, así que
//! **no la ejecuta el modelo**: la habilidad devuelve una [`ToolOutcome::Pending`]
//! que la persona confirma, y recién al confirmar el `execute` entrega el reporte
//! por el [`ReportSink`]. El cuerpo del reporte se **redacta** (los secretos se
//! tachan) antes de armar la acción, así nunca queda un secreto ni en el archivo
//! ni en el resumen que ve la persona. En v1 el destino es un archivo local (sin
//! red); el rasgo deja lista la puerta para un foro futuro por el broker, que
//! **no** se implementa acá.

use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use zbus::Connection;

use super::dbus::{opt_string_arg, string_arg};
use super::{tool, Skill, SkillCtx, ToolOutcome, PERMISSION_DIAGNOSTICS};
use crate::backend::{BoxFuture, ToolDef};
use crate::memory::filter::redact_secrets;
use vasak_assistant_protocol::{Error, PendingAction, DOMAIN_DIAGNOSTICS};
use vasak_system_protocol::{Crash, FailedUnit, SystemHealthProxy};

/// Cuántos crashes recientes trae `diagnose_system` por omisión.
const DEFAULT_CRASHES: u32 = 10;

/// El tope duro de crashes que trae `diagnose_system`: el `max_crashes` pedido se
/// recorta a esto, para acotar el tamaño de la respuesta que le llega al modelo.
const MAX_CRASHES: u32 = 50;

/// Plazo de una llamada al servicio de salud del sistema: zbus 5 no tiene timeout
/// por método, y un servicio conectado pero que no responde dejaría la llamada
/// esperando para siempre.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Plazo corto del sondeo de capacidad ([`SystemHealthSource::probe`]): barato,
/// sólo para saber si el servicio está en pie.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// El subdirectorio del asistente dentro de la carpeta de estado (el mismo que
/// usan la memoria y la configuración).
const STATE_SUBDIR: &str = "vasak-assistant";

/// La subcarpeta de reportes dentro de la carpeta de estado.
const REPORTS_SUBDIR: &str = "reports";

/// De dónde salen los datos de salud del sistema. Rasgo angosto para que las
/// pruebas pongan una fuente de mentira sin tocar el bus ni el servicio (el camino
/// principal de prueba). Cada método es asíncrono porque la fuente real habla por
/// D-Bus.
pub trait SystemHealthSource: Send + Sync {
    /// Las unidades del sistema que están en estado fallido.
    fn failed_units(&self) -> BoxFuture<'_, Result<Vec<FailedUnit>, Error>>;
    /// Los crashes más recientes, a lo sumo `max`.
    fn recent_crashes(&self, max: u32) -> BoxFuture<'_, Result<Vec<Crash>, Error>>;
    /// Un resumen barato: `(unidades fallidas, crashes recientes)`.
    fn summary(&self) -> BoxFuture<'_, Result<(u32, u32), Error>>;
    /// Si el servicio responde, para informar la capacidad. Barato y con plazo
    /// corto; ante cualquier duda, `false` (la capacidad se ve no disponible, nunca
    /// rota).
    fn probe(&self) -> BoxFuture<'_, bool>;
}

/// La fuente real: envuelve el `SystemHealthProxy` del contrato sobre una conexión
/// al bus de **sistema**, donde publica `vasak-system-health`. El proxy se arma por
/// llamada, que es barato.
pub struct DbusHealthSource {
    connection: Connection,
}

impl DbusHealthSource {
    pub fn new(connection: Connection) -> Self {
        Self { connection }
    }

    /// Un proxy al servicio de salud sobre la conexión guardada.
    async fn proxy(&self) -> Result<SystemHealthProxy<'_>, Error> {
        SystemHealthProxy::new(&self.connection)
            .await
            .map_err(health_error)
    }
}

impl SystemHealthSource for DbusHealthSource {
    fn failed_units(&self) -> BoxFuture<'_, Result<Vec<FailedUnit>, Error>> {
        Box::pin(async move {
            let proxy = self.proxy().await?;
            call_with_timeout(CALL_TIMEOUT, proxy.failed_units()).await
        })
    }

    fn recent_crashes(&self, max: u32) -> BoxFuture<'_, Result<Vec<Crash>, Error>> {
        Box::pin(async move {
            let proxy = self.proxy().await?;
            call_with_timeout(CALL_TIMEOUT, proxy.recent_crashes(max)).await
        })
    }

    fn summary(&self) -> BoxFuture<'_, Result<(u32, u32), Error>> {
        Box::pin(async move {
            let proxy = self.proxy().await?;
            call_with_timeout(CALL_TIMEOUT, proxy.summary()).await
        })
    }

    fn probe(&self) -> BoxFuture<'_, bool> {
        // Un `summary()` con plazo corto: si contesta, el servicio está en pie.
        // Ante cualquier error —sin servicio, sin bus, plazo vencido—, `false`.
        Box::pin(async move {
            let Ok(proxy) = self.proxy().await else {
                return false;
            };
            matches!(
                tokio::time::timeout(PROBE_TIMEOUT, proxy.summary()).await,
                Ok(Ok(_))
            )
        })
    }
}

/// Envuelve una llamada D-Bus en un plazo y traduce su error: zbus 5 no tiene
/// timeout por método. Si se vence, el servicio está conectado pero no responde, y
/// la llamada no espera para siempre.
async fn call_with_timeout<T>(
    timeout: Duration,
    call: impl std::future::Future<Output = zbus::Result<T>>,
) -> Result<T, Error> {
    match tokio::time::timeout(timeout, call).await {
        Ok(result) => result.map_err(health_error),
        Err(_) => Err(Error::Backend(
            "el servicio de salud del sistema no respondió a tiempo".into(),
        )),
    }
}

/// Un error del servicio de salud, para la persona, sin filtrar nada delicado del
/// cable.
fn health_error(error: impl std::fmt::Display) -> Error {
    Error::Backend(format!(
        "el servicio de salud del sistema no respondió: {error}"
    ))
}

/// A dónde fue a parar un reporte entregado: la ruta del archivo, en v1. Es lo que
/// devuelve un [`ReportSink`] para que quede registro de dónde quedó.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportReceipt {
    /// Dónde quedó el reporte (la ruta del archivo, en v1).
    pub location: String,
}

/// A dónde se entrega un reporte del problema. Rasgo para que las pruebas pongan
/// uno de mentira, y para que un foro futuro por el broker entre sin tocar la
/// habilidad. En v1, sólo [`FileReportSink`] (un archivo local).
pub trait ReportSink: Send + Sync {
    /// Entrega el reporte ya redactado. Devuelve dónde quedó, o un error si no se
    /// pudo.
    fn deliver(&self, report: String) -> BoxFuture<'_, Result<ReportReceipt, Error>>;
}

/// El sink de v1: escribe el reporte en un archivo dentro de la carpeta de estado
/// del servicio (`$STATE_DIRECTORY/reports/`, con respaldo a la de XDG). **Sólo
/// filesystem, sin red**: el demonio no tiene red, y el foro futuro irá por el
/// broker (otro sink).
pub struct FileReportSink;

impl FileReportSink {
    pub fn new() -> Self {
        Self
    }
}

impl Default for FileReportSink {
    fn default() -> Self {
        Self::new()
    }
}

impl ReportSink for FileReportSink {
    fn deliver(&self, report: String) -> BoxFuture<'_, Result<ReportReceipt, Error>> {
        // La escritura toca el disco: va a un hilo de bloqueo para no trabar el
        // runtime.
        Box::pin(async move {
            tokio::task::spawn_blocking(move || write_report(&report))
                .await
                .map_err(|error| {
                    Error::Backend(format!("no se pudo guardar el reporte: {error}"))
                })?
        })
    }
}

/// La carpeta de reportes dentro de la carpeta de estado. `$STATE_DIRECTORY`
/// (systemd, con un solo `StateDirectory=`) manda si está; si no, la de XDG
/// (`~/.local/state`, que `dirs` da absoluta) más `vasak-assistant`. Una base
/// relativa se descarta: `None`, y el reporte no se puede guardar. Mismo criterio
/// que la carpeta de la memoria.
fn reports_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("STATE_DIRECTORY").filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => dirs::state_dir()?.join(STATE_SUBDIR),
    };
    base.is_absolute().then(|| base.join(REPORTS_SUBDIR))
}

/// Escribe el reporte (ya redactado) en `reports/<timestamp>-<uuid>.md`, creando
/// la carpeta en modo `0700` si falta. Síncrono: lo corre `deliver` en un hilo de
/// bloqueo.
fn write_report(report: &str) -> Result<ReportReceipt, Error> {
    let dir = reports_dir()
        .ok_or_else(|| Error::Backend("no se pudo resolver la carpeta de reportes".into()))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|error| {
            Error::Backend(format!("no se pudo crear la carpeta de reportes: {error}"))
        })?;
    let name = format!("{}-{}.md", timestamp_secs(), uuid::Uuid::new_v4());
    let path = dir.join(name);
    std::fs::write(&path, report)
        .map_err(|error| Error::Backend(format!("no se pudo escribir el reporte: {error}")))?;
    Ok(ReportReceipt {
        location: path.to_string_lossy().into_owned(),
    })
}

/// Los segundos desde la época, para el nombre del archivo. Si el reloj está antes
/// de la época (no debería), 0.
fn timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Arma el cuerpo del reporte en Markdown a partir del título y el detalle. Pura:
/// la redacción de secretos la hace quien la llama, sobre el resultado.
fn compose_report(title: &str, details: &str) -> String {
    let mut report = format!("# Reporte de problema\n\n{}\n", title.trim());
    let details = details.trim();
    if !details.is_empty() {
        report.push('\n');
        report.push_str(details);
        report.push('\n');
    }
    report
}

/// La habilidad de diagnóstico del sistema. Guarda la fuente de salud (real o de
/// prueba) y el sink de reportes (real o de prueba).
pub struct DiagnosticsSkill {
    source: Arc<dyn SystemHealthSource>,
    sink: Arc<dyn ReportSink>,
}

impl DiagnosticsSkill {
    pub fn new(source: Arc<dyn SystemHealthSource>, sink: Arc<dyn ReportSink>) -> Self {
        Self { source, sink }
    }

    /// `max_crashes`: opcional, por omisión [`DEFAULT_CRASHES`], recortado a
    /// 0..=[`MAX_CRASHES`] (0 = sin crashes). Un valor que no es número es
    /// `InvalidArgs`.
    fn parse_max_crashes(args: &Value) -> Result<u32, Error> {
        match args.get("max_crashes") {
            None | Some(Value::Null) => Ok(DEFAULT_CRASHES),
            Some(value) => {
                let number = value
                    .as_i64()
                    .or_else(|| value.as_f64().map(|float| float.round() as i64))
                    .ok_or_else(|| Error::InvalidArgs("«max_crashes» no es un número.".into()))?;
                Ok(number.clamp(0, MAX_CRASHES as i64) as u32)
            }
        }
    }

    /// Lee la salud del sistema y se la devuelve al modelo: unidades fallidas,
    /// crashes recientes y el resumen de cuántos hay. Un error del servicio sube
    /// como `Backend`: la capacidad se ve no disponible, nunca rota.
    async fn diagnose_system(&self, args: &Value) -> Result<ToolOutcome, Error> {
        let max_crashes = Self::parse_max_crashes(args)?;
        let failed = self.source.failed_units().await?;
        let crashes = self.source.recent_crashes(max_crashes).await?;
        let (failed_count, crash_count) = self.source.summary().await?;
        let json = json!({
            "summary": {
                "failed_units": failed_count,
                "recent_crashes": crash_count,
            },
            "failed_units": failed.iter().map(failed_unit_json).collect::<Vec<_>>(),
            "crashes": crashes.iter().map(crash_json).collect::<Vec<_>>(),
        });
        Ok(ToolOutcome::Result(json.to_string()))
    }

    /// Prepara un reporte del problema para confirmar. No escribe nada acá: arma el
    /// cuerpo, lo **redacta** (tacha los secretos) y devuelve una acción pendiente
    /// cuyo `execute` entrega el reporte por el sink recién al confirmar. El resumen
    /// que ve la persona lleva el título, también redactado.
    fn report_problem(&self, args: &Value, ctx: &SkillCtx) -> Result<ToolOutcome, Error> {
        let title = string_arg(args, "title")?;
        if title.trim().is_empty() {
            return Err(Error::InvalidArgs(
                "el título del reporte está vacío".into(),
            ));
        }
        let details = opt_string_arg(args, "details")?;
        // El cuerpo se redacta ANTES de armar la acción: un secreto que el modelo
        // haya metido en el título o el detalle no queda ni en el archivo ni en el
        // resumen que ve la persona.
        let report = redact_secrets(&compose_report(&title, &details));
        let safe_title = redact_secrets(title.trim());
        let action = PendingAction::simple(
            uuid::Uuid::new_v4().to_string(),
            ctx.conversation_id.clone(),
            "report_problem",
            format!("Guardar un reporte del problema: «{safe_title}»"),
        );
        let sink = self.sink.clone();
        let execute = Box::new(move || -> BoxFuture<'static, Result<(), Error>> {
            Box::pin(async move {
                sink.deliver(report).await?;
                Ok(())
            })
        });
        Ok(ToolOutcome::Pending { action, execute })
    }
}

/// Una unidad fallida como JSON para el modelo.
fn failed_unit_json(unit: &FailedUnit) -> Value {
    json!({
        "unit": unit.unit,
        "active_state": unit.active_state,
        "sub_state": unit.sub_state,
        "result": unit.result,
        "user": unit.del_usuario,
    })
}

/// Un crash como JSON para el modelo.
fn crash_json(crash: &Crash) -> Value {
    json!({
        "realtime_us": crash.realtime_us,
        "unit_or_comm": crash.unit_or_comm,
        "signal": crash.signal,
        "exe": crash.exe,
    })
}

impl Skill for DiagnosticsSkill {
    fn domain(&self) -> &'static str {
        DOMAIN_DIAGNOSTICS
    }

    fn permission(&self) -> &'static str {
        PERMISSION_DIAGNOSTICS
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![
            tool(
                "diagnose_system",
                "Lee la salud del sistema para diagnosticar un problema: las unidades de \
                 systemd que fallaron y los crashes recientes (coredumps), con un resumen de \
                 cuántos hay. Sólo lectura, del servicio de salud del sistema. Útil cuando \
                 algo del sistema anda mal (un servicio caído, algo que se cierra solo).",
                json!({
                    "max_crashes": {"type": "integer", "description": "Cuántos crashes recientes traer como mucho (hasta 50, 0 para ninguno). Por omisión 10."}
                }),
                &[],
            ),
            tool(
                "report_problem",
                "Arma un reporte del problema diagnosticado y lo guarda en un archivo local \
                 para revisarlo o compartirlo después. No lo guarda: la persona lo confirma \
                 antes. Los secretos del texto se tachan antes de guardarlo.",
                json!({
                    "title": {"type": "string", "description": "Un título corto del problema."},
                    "details": {"type": "string", "description": "El detalle del problema: qué pasa, qué unidades o crashes están involucrados, cómo reproducirlo."}
                }),
                &["title"],
            ),
        ]
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
        ctx: &'a SkillCtx,
    ) -> BoxFuture<'a, Result<ToolOutcome, Error>> {
        Box::pin(async move {
            match name {
                "diagnose_system" => self.diagnose_system(args).await,
                "report_problem" => self.report_problem(args, ctx),
                other => Err(Error::InvalidArgs(format!(
                    "el diagnóstico del sistema no tiene una herramienta «{other}»"
                ))),
            }
        })
    }

    fn probe(&self) -> BoxFuture<'_, bool> {
        self.source.probe()
    }
}

#[cfg(test)]
#[path = "diagnostics_tests.rs"]
mod tests;
