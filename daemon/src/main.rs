//! El asistente de IA residente de VasakOS (Lince, por omisión).
//!
//! Fase 1: el servicio y el contrato. Expone D-Bus en el bus de sesión y
//! conversa con un modelo —local por omisión (Ollama), o un proveedor
//! compatible con OpenAI si la configuración lo elige— sin ninguna capacidad
//! sobre los datos del usuario. Las conversaciones viven en memoria.
//!
//! Fase 4: la memoria de Lince (`memory`), una base de grafos cifrada en la
//! carpeta de estado del servicio. Viene apagada; encendida, en esta fase
//! queda lista y vacía.
//!
//! No dibuja nada: el chat y el panel de Configuración son otras superficies
//! que le hablan por D-Bus. Por eso es un demonio de Rust y no una aplicación
//! de Tauri.

mod backend;
mod broker_client;
mod config;
mod conversations;
mod keyring;
mod logging;
mod memory;
mod service;
mod skills;
#[cfg(test)]
mod test_support;
mod untrusted;
mod wiring;

use std::sync::Arc;

use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info, warn};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::names::BusName;
use zbus::Connection;

use backend::{Limited, ModelBackend, RejectedBackend};
use broker_client::BrokerClient;
use conversations::Conversations;
use memory::Memory;
use service::AssistantService;
use vasak_assistant_ipc::socket_path;
use vasak_assistant_protocol::{SERVICE_NAME, SERVICE_PATH};
use wiring::Wiring;

/// El nombre tiene que quedar en nuestras manos. Con `DO_NOT_QUEUE` sólo somos
/// dueños si la respuesta es `PrimaryOwner` (o `AlreadyOwner`, que también somos
/// nosotros); `Exists` o `InQueue` significan que otro proceso lo tiene, y
/// seguir deja a un impostor recibiendo a los clientes —sobre todo la clave del
/// proveedor que manda Configuración—, así que se aborta el arranque (#47).
fn primary_owner_or_abort(reply: RequestNameReply) -> Result<(), String> {
    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => Ok(()),
        other => Err(format!(
            "el nombre {SERVICE_NAME} ya lo tiene otro proceso (respuesta {other}): \
             no se arranca para no dejar que un impostor reciba a los clientes"
        )),
    }
}

/// Sin cola, sin ofrecerse a reemplazo y sin reemplazar a nadie: las banderas
/// por omisión de zbus (`AllowReplacement | ReplaceExisting | DoNotQueue`)
/// dejan que un proceso posterior nos eche del nombre.
fn name_flags() -> zbus::fdo::RequestNameFlags {
    RequestNameFlags::DoNotQueue
}

/// La carpeta del corpus de ayuda que lee la habilidad `help`. Por omisión la que
/// instala el paquete (`/usr/share/vasak-assistant/help`); `VASAK_ASSISTANT_HELP_CORPUS`
/// la reemplaza, para pruebas y desarrollo. Es una carpeta de sólo lectura; **no se
/// recorre el home**.
fn help_corpus_dir() -> std::path::PathBuf {
    std::env::var_os("VASAK_ASSISTANT_HELP_CORPUS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/usr/share/vasak-assistant/help"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    logging::init();

    let settings = config::read_settings();
    // El llavero lo usan el cliente del broker (para leer la clave del proveedor
    // y pasarla en el sobre del IPC) y el servicio (para guardarla desde
    // Configuración).
    //
    // La conexión del cliente del llavero tiene que ser la MISMA que después
    // toma el nombre `ar.net.vasak.os.Assistant`: la puerta del esquema
    // protegido de vasak-keyring (`owns_name_and_executable`, vasak-keyring#55)
    // sólo deja leer, crear y reemplazar esos ítems a la conexión que posee el
    // nombre. Con una conexión aparte, tanto `SetProviderKey` como la lectura de
    // la clave del proveedor y de la llave de memoria dan `AccessDenied`, aunque
    // el ejecutable sea `/usr/bin/vasak-assistant`. Por eso se abre una sola
    // conexión acá y se sirve el objeto sobre ella más abajo.
    let wiring = Wiring::new(Connection::session().await?);
    let secrets = wiring.secrets.clone();
    // El demonio ya no habla con el modelo por TCP: le pide al broker por el
    // socket. Lee la configuración sólo para `info()` (local según config) y para
    // saber por qué dirección leer la clave; el destino real lo arma el broker.
    // El mismo cliente del broker sirve a la habilidad web (`web_fetch`), así que se
    // guarda un `Arc` aparte cuando hay con quién hablar; sin broker no hay web.
    let mut web_broker: Option<Arc<BrokerClient>> = None;
    let backend: Arc<dyn ModelBackend> = match config::select_backend(&settings) {
        Ok(selection) => {
            match socket_path() {
                Some(socket) => {
                    info!("{}", logging::backend_summary(&selection));
                    let client = Arc::new(BrokerClient::new(selection, secrets.clone(), socket));
                    web_broker = Some(client.clone());
                    Arc::new(Limited::new(client))
                }
                None => {
                    warn!("sin XDG_RUNTIME_DIR: no se puede contactar al broker de red");
                    Arc::new(RejectedBackend {
                    info: selection.info(),
                    reason: "El puente de red del asistente no está disponible (sin XDG_RUNTIME_DIR).".into(),
                })
                }
            }
        }
        Err(rejection) => {
            warn!(
                backend = rejection.info.provider.as_str(),
                "backend no disponible: {}", rejection.reason
            );
            Arc::new(RejectedBackend {
                info: rejection.info,
                reason: rejection.reason,
            })
        }
    };

    let conversations = Arc::new(Mutex::new(Conversations::default()));
    // Con un backend remoto, la memoria no se lee ni se escribe salvo que la
    // persona lo haya permitido.
    let remote_blocked = !backend.info().local && !settings.share_memory_with_remote;
    // `remote_blocked` mira lo configurado; la puerta de cada pedido mira el
    // modelo efectivo (`Memory::allowed_for`).
    let memory = Arc::new(
        Memory::from_env(secrets.clone())
            .with_remote_blocked(remote_blocked)
            .with_share_with_remote(settings.share_memory_with_remote),
    );
    info!(
        "{}",
        logging::startup_summary(&settings, &backend.info(), memory.is_enabled().await)
    );
    // Las habilidades le hablan al servicio de cuentas y a vasak-permissions por
    // su propia conexión al bus de sesión (la de servir se mueve al object
    // server más abajo). Correo y calendario comparten la conexión.
    let skills_bus = Connection::session().await?;
    // El almacén de cuentas vive en el bus de **sesión** (es un servicio del
    // usuario); `vasak-permissions`, en el del **sistema** en producción. El
    // verificador de permisos necesita ese otro bus: por el de sesión el nombre
    // no está y toda consulta de permiso fallaría.
    let permissions_bus = skills::dbus::permission_bus().await?;
    // La salud del sistema (unidades fallidas y crashes) la sirve
    // `vasak-system-health` en el bus de **sistema** (es de la máquina, no de la
    // sesión): la habilidad de diagnóstico le habla por una conexión aparte, como
    // el verificador de permisos tiene la suya.
    //
    // El bus de sistema es **opcional**, igual que el broker web: sin él (p. ej. un
    // build de depuración con `VASAK_PERMISSIONS_TEST_ROOT`, donde `permission_bus`
    // usa el de sesión), el arranque no se cae —la habilidad de diagnóstico no se
    // registra y la capacidad se ve no disponible, nunca rota (decisión 2)—.
    let system_bus = match Connection::system().await {
        Ok(bus) => Some(bus),
        Err(error) => {
            warn!(%error, "sin bus de sistema: la habilidad de diagnóstico queda sin registrar");
            None
        }
    };
    let mut skill_list: Vec<Arc<dyn skills::Skill>> = vec![
        Arc::new(skills::mail::MailSkill::new(skills_bus.clone())),
        Arc::new(skills::calendar::CalendarSkill::new(skills_bus.clone())),
        Arc::new(skills::contacts::ContactsSkill::new(skills_bus)),
        // Los archivos no van por un servicio: se leen del filesystem directo
        // dentro de las raíces que la persona configuró (ninguna por omisión).
        Arc::new(skills::files::FilesSkill::new(
            settings.lince_files_roots.clone(),
        )),
        // Los logs se leen corriendo `journalctl` como proceso hijo (lectura
        // local, sin red): va siempre, como los archivos, no depende del broker.
        Arc::new(skills::logs::LogsSkill::new(
            Arc::new(skills::logs::JournalctlReader::new()),
            settings.logs_allow_system,
            settings.logs_allowed_units.clone(),
        )),
        // El estado del sistema se lee directo de `/proc` y `/sys` (sin servicio ni
        // red): va siempre, como los logs y los archivos.
        Arc::new(skills::system::SystemStatusSkill::new(Arc::new(
            skills::system::ProcSource::new(),
        ))),
    ];
    // El diagnóstico del sistema lee la salud de la máquina (unidades fallidas y
    // crashes) del servicio `vasak-system-health` en el bus de sistema, y arma un
    // reporte del problema a un archivo local (sin red; el reporte lo confirma la
    // persona antes de escribirse). Como la web por el broker: sin bus de sistema no
    // se registra, y la capacidad se ve no disponible.
    if let Some(system_bus) = system_bus {
        skill_list.push(Arc::new(skills::diagnostics::DiagnosticsSkill::new(
            Arc::new(skills::diagnostics::DbusHealthSource::new(system_bus)),
            Arc::new(skills::diagnostics::FileReportSink::new()),
        )));
    }
    // La web va por el broker (el único con red); sin broker (socket caído o
    // backend rechazado) no se registra, y la capacidad se ve no disponible.
    if let Some(broker) = web_broker {
        skill_list.push(Arc::new(skills::web::WebSkill::new(
            broker,
            settings.web_allowed_hosts.clone(),
        )));
    }
    // La ayuda «cómo hacer las cosas» lee un corpus local de documentación (de sólo
    // lectura) y arma su índice en memoria al arrancar —**no recorre el home**—. La
    // carpeta instalada (`VASAK_ASSISTANT_HELP_CORPUS` o
    // `/usr/share/vasak-assistant/help`) tiene prioridad; si está vacía, inexistente
    // o ilegible, se usa el **seed embebido** en el binario (el extracto how-to que
    // versiona el repo), así la capacidad está disponible out-of-the-box. Siempre hay
    // corpus, pero si hasta el seed quedara vacío, no se registra y la capacidad se ve
    // no disponible, nunca rota.
    let help_corpus = match skills::help::HelpCorpus::from_dir(&help_corpus_dir()) {
        Ok(corpus) if !corpus.is_empty() => {
            info!(
                docs = corpus.len(),
                "corpus de ayuda cargado de la carpeta instalada"
            );
            corpus
        }
        Ok(_) => {
            let seed = skills::help::HelpCorpus::from_embedded_seed();
            info!(
                docs = seed.len(),
                "sin corpus instalado: se usa el seed embebido"
            );
            seed
        }
        Err(error) => {
            let seed = skills::help::HelpCorpus::from_embedded_seed();
            warn!(%error, docs = seed.len(), "corpus de ayuda ilegible: se usa el seed embebido");
            seed
        }
    };
    if help_corpus.is_empty() {
        info!("sin corpus de ayuda ni seed: la capacidad de ayuda queda no disponible");
    } else {
        skill_list.push(Arc::new(skills::help::HelpSkill::new(Arc::new(
            help_corpus,
        ))));
    }
    let mail = Arc::new(skills::MailChat {
        skills: skills::SkillRegistry::new(skill_list),
        permission: Arc::new(skills::mail::DbusPermission::new(permissions_bus)),
        pending: parking_lot::Mutex::new(skills::PendingActions::default()),
        plans: parking_lot::Mutex::new(skills::PendingPlans::default()),
        share_mail_with_remote: settings.share_mail_with_remote,
        share_calendar_with_remote: settings.share_calendar_with_remote,
        share_contacts_with_remote: settings.share_contacts_with_remote,
        share_files_with_remote: settings.share_files_with_remote,
        share_logs_with_remote: settings.share_logs_with_remote,
        share_status_with_remote: settings.share_status_with_remote,
        share_diagnostics_with_remote: settings.share_diagnostics_with_remote,
    });
    // Los atajos instantáneos le hablan al escritorio (`org.vasak.os.Desktop`) por
    // su propia conexión al bus de **sesión**. El emparejado de frases funciona
    // siempre; ejecutar un atajo depende de que el escritorio esté en el bus (si
    // no, se le informa parejo a la persona). Las frases de fábrica se pueden
    // extender con `shortcuts.json` de la carpeta de estado, nunca las acciones.
    let shortcuts = skills::shortcuts::Shortcuts::new(
        Arc::new(skills::shortcuts::ZbusDesktop::new(
            Connection::session().await?,
        )),
        skills::shortcuts::load_extra_phrases(),
    );
    let service = AssistantService {
        backend,
        conversations: conversations.clone(),
        remote_allowed: settings.allow_remote,
        secrets,
        memory,
        labels: Arc::new(service::BusLabels),
        mail,
        shortcuts,
    };

    // Se sirve el objeto sobre la conexión que ya se usa como cliente del
    // llavero (ver arriba), para que una sola conexión posea el nombre y hable
    // con el llavero. zbus le da un object server a cualquier `Connection`.
    wiring.serve(SERVICE_PATH, service).await?;
    let connection = wiring.connection.clone();
    // Primero la suscripción y después el nombre: así no hay un cliente que
    // abra conversaciones y se vaya sin que nos enteremos.
    let mut departures = zbus::fdo::DBusProxy::new(&connection)
        .await?
        .receive_name_owner_changed()
        .await?;
    // `DO_NOT_QUEUE` y sin `AllowReplacement`: si otro proceso de la sesión ya
    // tiene el nombre no nos encolamos, y una vez que es nuestro nadie nos lo
    // puede quitar con `ReplaceExisting`. zbus devuelve el `Exists` del bus
    // (nombre ya tomado) como `NameTaken`; lo encaminamos al mismo chequeo para
    // abortar en un solo lugar y con un log claro.
    let reply = match connection
        .request_name_with_flags(SERVICE_NAME, name_flags().into())
        .await
    {
        Ok(reply) => reply,
        Err(zbus::Error::NameTaken) => RequestNameReply::Exists,
        Err(error) => return Err(error.into()),
    };
    if let Err(message) = primary_owner_or_abort(reply) {
        error!("{message}");
        return Err(message.into());
    }
    info!(name = SERVICE_NAME, "servicio en el bus de sesión");

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    loop {
        tokio::select! {
            Some(change) = departures.next() => {
                let Ok(args) = change.args() else { continue };
                // Una conexión que se cerró: su nombre único se queda sin dueño.
                if let (BusName::Unique(name), None) = (args.name(), args.new_owner().as_ref()) {
                    // Olvidarlas al irse el dueño no es borrarlas: sus
                    // resúmenes en la memoria quedan, que para eso están
                    // (recordar conversaciones pasadas). Sólo
                    // `DeleteConversation`, que es pedirlo, los borra.
                    let released = conversations.lock().release_owner(name.as_str());
                    if released > 0 {
                        info!(sender = %name, released, "la conexión se fue: se liberan sus conversaciones");
                    }
                }
            }
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
        }
    }
    info!("saliendo");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::PrivateBus;

    #[test]
    fn dueno_primario_o_ya_dueno_dejan_arrancar() {
        assert_eq!(
            primary_owner_or_abort(RequestNameReply::PrimaryOwner),
            Ok(())
        );
        assert_eq!(
            primary_owner_or_abort(RequestNameReply::AlreadyOwner),
            Ok(())
        );
    }

    #[test]
    fn nombre_ocupado_o_en_cola_abortan_nombrando_el_servicio() {
        for reply in [RequestNameReply::Exists, RequestNameReply::InQueue] {
            let message = primary_owner_or_abort(reply).unwrap_err();
            assert!(message.contains(SERVICE_NAME), "{message}");
        }
    }

    /// Lo que cierra el squat: con las banderas del demonio, otro proceso no
    /// puede echarlo del nombre pidiéndolo con `ReplaceExisting`, y quien llega
    /// segundo no se encola.
    #[tokio::test]
    async fn por_un_bus_real_nadie_le_quita_el_nombre_al_demonio_ni_se_encola() {
        let Some(bus) = PrivateBus::start_or_skip() else {
            return;
        };
        let daemon = bus.connect().await;
        let first = daemon
            .request_name_with_flags(SERVICE_NAME, name_flags().into())
            .await
            .unwrap();
        assert_eq!(primary_owner_or_abort(first), Ok(()));

        // Con `ReplaceExisting` y sin `DoNotQueue` el que llega queda en la cola
        // (no es dueño); con `DoNotQueue` zbus traduce `Exists` en `NameTaken`.
        let squatter = bus.connect().await;
        let replace = squatter
            .request_name_with_flags(SERVICE_NAME, RequestNameFlags::ReplaceExisting.into())
            .await;
        assert!(
            matches!(replace, Ok(RequestNameReply::InQueue)),
            "{replace:?}"
        );
        let second = bus
            .connect()
            .await
            .request_name_with_flags(SERVICE_NAME, name_flags().into())
            .await;
        assert!(matches!(second, Err(zbus::Error::NameTaken)), "{second:?}");

        let dbus = zbus::fdo::DBusProxy::new(&squatter).await.unwrap();
        let owner = dbus
            .get_name_owner(SERVICE_NAME.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(owner.as_str(), daemon.unique_name().unwrap().as_str());
    }
}
