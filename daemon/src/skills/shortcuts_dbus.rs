//! El envoltorio de D-Bus de los atajos: cómo se le habla de verdad al
//! escritorio (`org.vasak.os.Desktop`) y la verificación del dueño del nombre.
//!
//! Vive aparte de [`super::shortcuts`] para **excluirlo de cobertura**: es glue de
//! D-Bus que no se puede probar sin un bus de sesión con un `org.vasak.os.Desktop`
//! real y el `/proc/<pid>/cgroup` de una unidad de systemd. El mismo criterio que
//! `diagnostics_dbus.rs` (y la exclusión en `.github/.github/workflows/app.yml`).
//! La lógica testeable —el emparejado de frases y la decisión directo/confirma—
//! vive en [`super::shortcuts`]; la parte pura de la verificación
//! ([`cgroup_is_service`]) vive en el protocolo y está probada ahí.

use super::dbus::{backend_error, call_with_timeout, CALL_TIMEOUT};
use super::shortcuts::DesktopBus;
use crate::backend::BoxFuture;
use vasak_assistant_protocol::{cgroup_is_service, Error};

/// El nombre del servicio del escritorio en el bus de **sesión**, dónde vive su
/// objeto y la unidad de usuario a la que systemd lo mapea (para verificar al
/// dueño del nombre). El servicio despacha por nombre de método y no filtra por
/// ruta ni interfaz, pero se usan las convencionales —las mismas que usan los
/// demás clientes del escritorio— para que la llamada quede bien formada.
const DESKTOP_SERVICE: &str = "org.vasak.os.Desktop";
const DESKTOP_PATH: &str = "/org/vasak/os/Desktop";
const DESKTOP_UNIT: &str = "vasak-desktop.service";

/// El [`DesktopBus`] real: le habla al escritorio por una conexión al bus de
/// sesión.
pub struct ZbusDesktop {
    connection: zbus::Connection,
}

impl ZbusDesktop {
    pub fn new(connection: zbus::Connection) -> Self {
        Self { connection }
    }
}

impl DesktopBus for ZbusDesktop {
    fn invoke<'a>(&'a self, member: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            verify_desktop_owner(&self.connection).await?;
            // Se espera respuesta a propósito: el escritorio contesta apenas
            // despacha (los métodos que siguen trabajando lo hacen en otra tarea),
            // así que un `Failed` sincrónico vuelve como error y se puede informar,
            // y el plazo evita quedar colgado si no contesta.
            call_with_timeout(
                CALL_TIMEOUT,
                self.connection.call_method(
                    Some(DESKTOP_SERVICE),
                    DESKTOP_PATH,
                    Some(DESKTOP_SERVICE),
                    member,
                    &(),
                ),
            )
            .await
            .map(|_message| ())
        })
    }
}

/// Comprueba que el dueño de `org.vasak.os.Desktop` en el bus de sesión es el
/// escritorio real —su proceso corre en el cgroup de `vasak-desktop.service`—
/// antes de invocarle un método. Falla cerrado ([`Error::AccessDenied`]) si no se
/// puede resolver el dueño, leer su pid o leer su cgroup, o si no coincide.
async fn verify_desktop_owner(connection: &zbus::Connection) -> Result<(), Error> {
    use zbus::names::BusName;

    let deny = |motivo: String| Error::AccessDenied(motivo);

    let bus = zbus::fdo::DBusProxy::new(connection)
        .await
        .map_err(backend_error)?;
    let service = BusName::try_from(DESKTOP_SERVICE)
        .map_err(|error| deny(format!("nombre del escritorio inválido: {error}")))?;
    let owner = bus.get_name_owner(service).await.map_err(|error| {
        deny(format!(
            "nadie es dueño de {DESKTOP_SERVICE}: el escritorio no está en el bus ({error})"
        ))
    })?;
    let pid = bus
        .get_connection_unix_process_id(BusName::Unique(owner.into()))
        .await
        .map_err(|error| deny(format!("no se pudo leer el pid del escritorio: {error}")))?;
    // El daemon corre sobre Tokio, así que la lectura del cgroup va por su API
    // async. `/proc/<pid>/cgroup` es un pseudo-archivo del kernel y la lectura no
    // bloquea en la práctica, pero `tokio::fs` la deja igual fuera del executor.
    // (El protocolo la lee síncrona a propósito, por portabilidad del crate; acá
    // no hay esa restricción. Unificar las dos sigue como follow-up, #115.)
    let cgroup = tokio::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .await
        .map_err(|error| deny(format!("no se pudo leer el cgroup del escritorio: {error}")))?;
    if cgroup_is_service(&cgroup, DESKTOP_UNIT) {
        Ok(())
    } else {
        Err(deny(format!(
            "el dueño de {DESKTOP_SERVICE} no es {DESKTOP_UNIT}: no se ejecuta el atajo"
        )))
    }
}
