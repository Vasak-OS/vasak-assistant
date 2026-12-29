//! El envoltorio irreducible de D-Bus de la habilidad de diagnóstico: la fuente
//! real de datos de salud del sistema.
//!
//! Vive en su propio archivo a propósito. [`DbusHealthSource`] abre una conexión
//! al bus de **sistema**, arma el `SystemHealthProxy` del contrato y le hace las
//! llamadas reales a `vasak-system-health`; no se puede ejercitar sin un bus y el
//! servicio corriendo, así que no se cubre con pruebas y se **excluye de
//! cobertura** (como `commands.rs`/`icon_extract.rs` en otras apps del taller). Lo
//! testeable —los rasgos, la habilidad, las funciones puras, el `FileReportSink` y
//! `call_with_timeout`/`CALL_TIMEOUT`/`PROBE_TIMEOUT`— se queda en `diagnostics.rs`.

use zbus::Connection;

use super::diagnostics::{
    call_with_timeout, health_error, SystemHealthSource, CALL_TIMEOUT, PROBE_TIMEOUT,
};
use crate::backend::BoxFuture;
use vasak_assistant_protocol::Error;
use vasak_system_protocol::{Crash, FailedUnit, SystemHealthProxy};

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
