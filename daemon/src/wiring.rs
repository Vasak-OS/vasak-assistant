//! La conexión de sesión del demonio: una sola, para el nombre y para el llavero.
//!
//! La puerta del esquema protegido de `vasak-keyring` (`owns_name_and_executable`,
//! vasak-keyring#55) sólo deja leer, crear y reemplazar los ítems de
//! `ar.net.vasak.os.Assistant` a la conexión que **posee ese nombre**. Si el
//! cliente del llavero usara otra conexión que la que lo toma, la clave del
//! proveedor y la llave de la memoria darían `AccessDenied`. Por eso el cliente
//! del llavero y el objeto servido salen de la misma [`Wiring`].

use std::sync::Arc;

use zbus::object_server::Interface;
use zbus::Connection;

use crate::keyring::SecretService;

/// La conexión del demonio y el cliente del llavero que habla por ella.
pub struct Wiring {
    pub connection: Connection,
    pub secrets: Arc<SecretService>,
}

impl Wiring {
    /// El cliente del llavero comparte `connection` (un clon es la misma
    /// conexión, con el mismo nombre único).
    pub fn new(connection: Connection) -> Self {
        let secrets = Arc::new(SecretService {
            connection: connection.clone(),
        });
        Self {
            connection,
            secrets,
        }
    }

    /// Sirve `iface` sobre la misma conexión que usa el llavero, para que la
    /// que toma el nombre sea la que habla con él.
    pub async fn serve<I: Interface>(&self, path: &str, iface: I) -> zbus::Result<bool> {
        self.connection.object_server().at(path, iface).await
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{timeout, Duration};
    use vasak_assistant_protocol::{SERVICE_NAME, SERVICE_PATH};
    use zbus::interface;
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::OwnedObjectPath;

    use super::*;
    use crate::keyring::SecretSource;
    use crate::test_support::PrivateBus;

    /// El Secret Service de mentira con la puerta de `vasak-keyring`: sólo
    /// contesta a la conexión que posee `ar.net.vasak.os.Assistant`.
    struct GatedSecrets;

    #[interface(name = "org.freedesktop.Secret.Service")]
    impl GatedSecrets {
        async fn search_items(
            &self,
            _attributes: std::collections::HashMap<String, String>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] connection: &Connection,
        ) -> zbus::fdo::Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>)> {
            let caller = header.sender().map(|sender| sender.to_string());
            let owner = zbus::fdo::DBusProxy::new(connection)
                .await?
                .get_name_owner(SERVICE_NAME.try_into().unwrap())
                .await
                .ok()
                .map(|owner| owner.to_string());
            if caller.is_some() && caller == owner {
                Ok((vec![], vec![]))
            } else {
                Err(zbus::fdo::Error::AccessDenied(format!(
                    "{SERVICE_NAME} lo tiene {owner:?}, no {caller:?}"
                )))
            }
        }
    }

    /// Un objeto cualquiera en el lugar del servicio del asistente.
    struct Stub;

    #[interface(name = "ar.net.vasak.os.AssistantStub")]
    impl Stub {
        fn ping(&self) {}

        #[zbus(signal)]
        async fn pinged(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    }

    #[tokio::test]
    async fn el_llavero_lo_usa_la_misma_conexion_que_posee_el_nombre_del_servicio() {
        let Some(bus) = PrivateBus::start_or_skip() else {
            return;
        };
        let _llavero = {
            let connection = bus.connect().await;
            connection
                .object_server()
                .at("/org/freedesktop/secrets", GatedSecrets)
                .await
                .unwrap();
            connection
                .request_name("org.freedesktop.secrets")
                .await
                .unwrap();
            connection
        };

        let wiring = Wiring::new(bus.connect().await);
        wiring.serve(SERVICE_PATH, Stub).await.unwrap();
        wiring
            .connection
            .request_name_with_flags(SERVICE_NAME, crate::name_flags().into())
            .await
            .unwrap();

        let respuesta = timeout(
            Duration::from_secs(10),
            wiring.secrets.has_key("https://api.openai.com/v1/"),
        )
        .await
        .expect("el llavero de prueba responde");
        assert_eq!(
            respuesta.map_err(|error| error.to_string()),
            Ok(false),
            "el llavero rechazó al cliente: no usa la conexión que posee el nombre"
        );
    }
}
