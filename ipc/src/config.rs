//! Con qué backend responder, y qué datos puede compartir con un remoto.
//!
//! La decisión se lee de **dos** fuentes al arrancar:
//!
//! - **La decisión de proveedor remoto** —`backend`, `url`, `model`,
//!   `allow_remote`: qué modelo, en qué dirección, y si la conversación puede
//!   salir de la máquina— vive en `provider.json`, dentro de la carpeta de
//!   estado del asistente (`~/.local/state/vasak-assistant/`, que systemd crea
//!   con `StateDirectory=` en modo `0700`). **No** en `vasak.conf**: ese archivo
//!   lo puede escribir cualquier app con `file,` (una AppImage), y poniendo
//!   `allow_remote: true` y su propia URL mandaría las conversaciones a su
//!   servidor (#51). El perfil AppArmor `vasak-appimage` niega escribir la
//!   carpeta de estado; el servicio, además, la lee sin seguir symlinks
//!   ([`crate::pathsafe`]). Ese archivo lo escribe el panel de Configuración por
//!   D-Bus (`SetProvider`, ver [`write_provider`]); ya no se edita a mano.
//!
//!   ```json
//!   {
//!     "backend": "openai",
//!     "url": "https://api.openai.com/v1",
//!     "model": "gpt-4o-mini",
//!     "allow_remote": true
//!   }
//!   ```
//!
//! - **Las decisiones finas** —qué datos se comparten con un remoto
//!   (`share_*_with_remote`) y el alcance de las habilidades
//!   (`lince_files_roots`, `web_allowed_hosts`)— viven en `scope.json`, dentro
//!   de la misma carpeta de estado no escribible por una app confinada (ver
//!   [`write_scope`], [`read_scope`]). **Ya no** en la sección `assistant` de
//!   `vasak.conf`: ese archivo lo puede escribir cualquier app con `file,`, y
//!   poniendo `web_allowed_hosts` o `lince_files_roots` propios ensancharía el
//!   alcance de las habilidades sin pasar por el panel (#67, H1). Lo escribe el
//!   panel de Configuración por D-Bus (`SetScope`); el demonio sólo lo lee. Sin
//!   un remoto configurado en `provider.json` los `share_*` no habilitan nada:
//!   no hay destino al que compartir.
//!
//!   ```json
//!   {
//!     "share_memory_with_remote": true,
//!     "lince_files_roots": ["~/Documentos"],
//!     "web_allowed_hosts": ["docs.rs"]
//!   }
//!   ```
//!
//! Sin `provider.json` o `scope.json`, o con un archivo ilegible, queda lo de
//! siempre: Ollama en `127.0.0.1:11434`, local, `allow_remote` en `false` y nada
//! compartido. Un cambio en cualquiera de los dos pide `systemctl --user restart
//! vasak-assistant`. **La clave del proveedor nunca va en ninguno de los dos**:
//! se lee de `vasak-keyring` (ver [`crate::keyring`]).

use std::net::IpAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::Url;
use vasak_assistant_protocol::{ModelInfo, PROVIDER_ANTHROPIC, PROVIDER_OLLAMA, PROVIDER_OPENAI};

pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
/// llama.cpp server escucha ahí por omisión; es el compatible con OpenAI más
/// probable en la máquina.
pub const DEFAULT_OPENAI_URL: &str = "http://127.0.0.1:8080/v1";
/// La Messages API de Anthropic. Es remoto: pide `allow_remote`, https y modelo.
pub const DEFAULT_ANTHROPIC_URL: &str = "https://api.anthropic.com/v1";

/// Cómo se autentica el pedido de modelo contra el proveedor.
///
/// - `ApiKey` (por omisión): una clave del llavero va en la cabecera del pedido
///   (`x-api-key` en Anthropic, `Authorization: Bearer` en OpenAI). La lee el
///   demonio y se la pasa al broker en el sobre.
/// - `Oauth`: el login web de Anthropic (`ant auth login`). El token lo obtiene y
///   refresca el **broker** corriendo `ant`; el demonio no toca ninguna credencial
///   y el sobre no lleva ninguna. Sólo Anthropic la usa; en cualquier otro backend
///   se fuerza `ApiKey`.
///
/// Serializa `api_key` / `oauth`. Un `provider.json` viejo sin el campo queda en
/// `ApiKey`, igual que hoy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    #[default]
    ApiKey,
    Oauth,
}

impl AuthMethod {
    /// Para `skip_serializing_if` en [`Provider`]: el valor por omisión (la clave)
    /// no se escribe en `provider.json`, para que el archivo quede como el ejemplo
    /// documentado (sólo `oauth`, que no es el default, aparece). Al leerlo, un
    /// campo ausente vuelve a `ApiKey` (`serde(default)`), así que el viaje de ida y
    /// vuelta se conserva.
    fn is_default(&self) -> bool {
        matches!(self, AuthMethod::ApiKey)
    }

    /// El método como cadena, la misma que serializa `serde` (`snake_case`): para
    /// cruzar la firma D-Bus de `GetProvider`, donde viaja como texto.
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthMethod::ApiKey => "api_key",
            AuthMethod::Oauth => "oauth",
        }
    }

    /// Parsea el método que llega por la firma D-Bus de `SetProvider`. Tolerante:
    /// `oauth` (sin importar mayúsculas ni espacios) es el login web; cualquier otra
    /// cosa —incluida la cadena vacía o un valor desconocido— cae a `ApiKey`, igual
    /// que un `provider.json` sin el campo (`serde(default)`).
    pub fn from_arg(value: &str) -> Self {
        if value.trim().eq_ignore_ascii_case("oauth") {
            AuthMethod::Oauth
        } else {
            AuthMethod::ApiKey
        }
    }
}

/// La configuración efectiva del asistente, ya reunida de sus dos fuentes: la
/// decisión de proveedor (`backend`, `url`, `model`, `allow_remote`,
/// `auth_method`) sale de `provider.json`; el alcance fino (`share_*_with_remote`,
/// `lince_files_roots`, `web_allowed_hosts`) sale de `scope.json` (ver
/// [`read_settings`]). Lo que falta toma el valor por omisión.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `ollama` (por omisión) u `openai`. De `provider.json`.
    pub backend: Option<String>,
    /// La dirección base. Por omisión, la local de cada backend. De
    /// `provider.json`.
    pub url: Option<String>,
    /// El modelo. Por omisión, el primero que tenga el backend; un remoto lo
    /// exige. De `provider.json`.
    pub model: Option<String>,
    /// Si se permite un backend remoto (un host que no es de loopback). Por
    /// omisión no: la conversación no sale de la máquina sin que la persona lo
    /// haya elegido. De `provider.json` (la fuente que una app confinada no
    /// puede escribir): es el permiso que decide si la conversación sale de la
    /// caja, y por eso no se confía desde `vasak.conf`.
    pub allow_remote: bool,
    /// Cómo se autentica contra el proveedor: `api_key` (por omisión) u `oauth`
    /// (login web vía `ant`, sólo Anthropic). De `provider.json`, como el resto de
    /// la decisión de proveedor: lo que diga `vasak.conf` se descarta.
    /// [`select_backend`] lo fuerza a `ApiKey` salvo cuando el backend es Anthropic.
    pub auth_method: AuthMethod,
    /// Si la memoria del asistente se usa también con un backend remoto (se
    /// manda en el contexto y se aprende de esas conversaciones). Por omisión
    /// no: con un remoto, la memoria no se lee ni se escribe.
    pub share_memory_with_remote: bool,
    /// Si el correo (lo que leen las herramientas) se comparte con un backend
    /// remoto. Es una decisión propia, aparte de la de la memoria: la de la
    /// memoria NO la satisface. Por omisión no: en operación normal, con un
    /// remoto no se ofrecen sus herramientas ni le llega su contenido. Queda un
    /// caso de borde: si un modelo local reapunta a un runner remoto a mitad de
    /// pedido, un resultado de correo ya pudo haber salido en esa consulta; el
    /// servicio lo avisa después de hecho (`UNSAFE_REMOTE_AFTER_SEND`). No es,
    /// entonces, una garantía dura.
    pub share_mail_with_remote: bool,
    /// Si el calendario (lo que leen sus herramientas) se comparte con un backend
    /// remoto. Decisión propia, aparte de la del correo y la de la memoria:
    /// ninguna la satisface. Por omisión no, con el mismo alcance y el mismo caso
    /// de borde que [`Settings::share_mail_with_remote`].
    pub share_calendar_with_remote: bool,
    /// Si los contactos (lo que leen sus herramientas) se comparten con un backend
    /// remoto. Decisión propia, aparte de las demás: ninguna la satisface. Por
    /// omisión no, con el mismo alcance que [`Settings::share_mail_with_remote`]
    /// (los contactos son sólo lectura, así que no tienen el caso del envío).
    pub share_contacts_with_remote: bool,
    /// Si los archivos (lo que leen sus herramientas) se comparten con un backend
    /// remoto. Decisión propia, aparte de las demás. Por omisión no: con un
    /// remoto, el contenido de los archivos no se le manda ni se ofrecen sus
    /// herramientas.
    pub share_files_with_remote: bool,
    /// Las carpetas que Lince puede leer (el alcance fino de la habilidad de
    /// archivos). Rutas absolutas, o con `~/` inicial. Por omisión **ninguna**:
    /// sin configurar una carpeta, Lince no ve archivos (la capacidad se ve no
    /// disponible). Nunca todo el disco por defecto. El recurso `files` de
    /// `vasak-permissions` es el on/off grueso; esto es qué puede ver.
    pub lince_files_roots: Vec<String>,
    /// Los hosts web que Lince puede leer (el alcance fino de la habilidad web).
    /// El **broker** —el único con red— es el dueño de este destino: lee esta lista
    /// y rechaza cualquier host que no sea una entrada ni su subdominio. Por omisión
    /// **ninguno**: sin un host configurado, Lince no sale a la web (la capacidad se
    /// ve no disponible). Nunca toda la web por defecto. El recurso `web` de
    /// `vasak-permissions` es el on/off grueso; esto es a qué sitios puede llegar.
    pub web_allowed_hosts: Vec<String>,
    /// Si los logs del sistema (lo que lee la habilidad de logs) se comparten con
    /// un backend remoto. Decisión propia, aparte de las demás. Por omisión no:
    /// con un remoto, las líneas del journal no se le mandan ni se ofrecen sus
    /// herramientas.
    pub share_logs_with_remote: bool,
    /// Si el estado del sistema (lo que lee la habilidad de estado: CPU, memoria,
    /// batería, red, procesos) se comparte con un backend remoto. Decisión propia,
    /// aparte de las demás. Por omisión no: con un remoto, el estado no se le manda
    /// ni se ofrecen sus herramientas.
    pub share_status_with_remote: bool,
    /// Si el diagnóstico del sistema (lo que lee la habilidad de diagnóstico del
    /// servicio de salud: unidades fallidas y crashes) se comparte con un backend
    /// remoto. Decisión propia, aparte de las demás. Por omisión no: con un remoto,
    /// el diagnóstico no se le manda ni se ofrecen sus herramientas.
    pub share_diagnostics_with_remote: bool,
    /// Si la habilidad de logs puede leer el journal de **sistema** (`--system`),
    /// y no sólo el del usuario (`--user`). Por omisión no: los logs de sistema
    /// pueden traer datos de otras sesiones y servicios, así que se habilitan
    /// aparte. El acceso real al journal de sistema lo da la pertenencia de la
    /// cuenta al grupo `systemd-journal`; esto es el consentimiento del panel.
    pub logs_allow_system: bool,
    /// Las unidades de systemd que la habilidad de logs puede consultar (el
    /// alcance fino de qué servicios se pueden mirar). Por omisión **ninguna
    /// restricción**: con la lista vacía se puede pedir cualquier unidad; con una
    /// lista, sólo las que figuran. Es un recorte opcional, no un on/off.
    pub logs_allowed_units: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Ollama,
    OpenAi,
    Anthropic,
}

/// El backend elegido, ya validado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub kind: BackendKind,
    /// La dirección base, terminada siempre en `/` para que `join` agregue la
    /// ruta en vez de reemplazar el último tramo (`.../v1` + `models`).
    pub url: Url,
    pub model: Option<String>,
    /// El host es de loopback. Sale de la dirección, no de lo que alguien
    /// declare.
    pub local: bool,
    /// Cómo autenticar: con clave del llavero (`ApiKey`) o con el token del login
    /// web (`Oauth`). Sólo es `Oauth` cuando el backend es Anthropic; para los demás
    /// [`select_backend`] lo deja en `ApiKey`.
    pub auth_method: AuthMethod,
}

impl Selection {
    pub fn info(&self) -> ModelInfo {
        ModelInfo {
            provider: provider_name(self.kind).into(),
            name: self.model.clone().unwrap_or_default(),
            local: self.local,
            host: self.url.host_str().unwrap_or_default().into(),
        }
    }
}

/// Por qué la configuración no se puede usar, con lo que se sabe del backend
/// para que el estado lo muestre.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub info: ModelInfo,
    pub reason: String,
}

pub fn provider_name(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Ollama => PROVIDER_OLLAMA,
        BackendKind::OpenAi => PROVIDER_OPENAI,
        BackendKind::Anthropic => PROVIDER_ANTHROPIC,
    }
}

/// Si el host de la dirección es la propia máquina: `localhost` o una IP de
/// loopback. Cualquier otro nombre cuenta como remoto, aunque resuelva a
/// loopback: ante la duda, se trata como que sale de la caja.
pub fn is_local(url: &Url) -> bool {
    // `host_str` da las IPv6 entre corchetes (`[::1]`).
    let host = url.host_str().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Decide el backend a partir de la configuración. Es pura: no lee archivos ni
/// habla con nadie.
///
/// - El backend tiene que ser `ollama`, `openai` o `anthropic`.
/// - La dirección, `http` o `https`, sin usuario ni contraseña.
/// - Local (host de loopback): `http` o `https`; el modelo puede faltar.
/// - Remoto: sólo con `allow_remote`, sólo por `https` (la conversación y la
///   clave no viajan en claro) y con el modelo explícito (elegir solo el
///   primero de un proveedor remoto podría ser cualquiera, y cobrarse).
pub fn select_backend(settings: &Settings) -> Result<Selection, Rejection> {
    let backend = clean(settings.backend.as_deref()).unwrap_or(PROVIDER_OLLAMA);
    let model = clean(settings.model.as_deref()).map(str::to_owned);
    let kind = match backend {
        PROVIDER_OLLAMA => BackendKind::Ollama,
        PROVIDER_OPENAI => BackendKind::OpenAi,
        PROVIDER_ANTHROPIC => BackendKind::Anthropic,
        other => {
            return Err(Rejection {
                info: ModelInfo {
                    provider: other.into(),
                    name: model.unwrap_or_default(),
                    local: true,
                    host: String::new(),
                },
                // El motivo NO repite el backend crudo del llamador: si alguien
                // pega una clave en el campo volvería en el `InvalidArgs`. Se
                // nombran sólo los válidos. El dato estructurado (`info.provider`)
                // sí lo lleva, para el estado, y no viaja en los errores de args.
                reason: format!(
                    "Ese backend no existe: tiene que ser «{PROVIDER_OLLAMA}», «{PROVIDER_OPENAI}» o «{PROVIDER_ANTHROPIC}»."
                ),
            });
        }
    };
    let raw_url = clean(settings.url.as_deref()).unwrap_or(match kind {
        BackendKind::Ollama => DEFAULT_OLLAMA_URL,
        BackendKind::OpenAi => DEFAULT_OPENAI_URL,
        BackendKind::Anthropic => DEFAULT_ANTHROPIC_URL,
    });
    // Mientras no haya una dirección legible no se habla con nadie: cuenta
    // como local.
    let reject_unparsed = |reason: String| Rejection {
        info: ModelInfo {
            provider: provider_name(kind).into(),
            name: model.clone().unwrap_or_default(),
            local: true,
            host: String::new(),
        },
        reason,
    };
    let url = normalize_url(raw_url).map_err(reject_unparsed)?;

    // Un modelo `:cloud`/`-cloud` de Ollama corre en ollama.com aunque se le
    // hable al Ollama local: su conversación (y, fase 4, la memoria) sale de la
    // máquina. Cuenta como remoto para el permiso, pero no para el transporte —
    // el salto al loopback sigue siendo http y el cifrado hacia la nube lo pone
    // Ollama—, así que no se le exige https ni modelo explícito.
    let transport_local = is_local(&url);
    let cloud = kind == BackendKind::Ollama && model.as_deref().is_some_and(is_ollama_cloud_model);
    // El método de autenticación sólo tiene sentido para Anthropic (el login web es
    // suyo); OpenAI y Ollama usan siempre clave. Así un `auth_method: oauth` pegado
    // en la config de otro backend no cambia cómo se le habla.
    let auth_method = if kind == BackendKind::Anthropic {
        settings.auth_method
    } else {
        AuthMethod::ApiKey
    };
    let selection = Selection {
        kind,
        local: transport_local && !cloud,
        url,
        model,
        auth_method,
    };
    if selection.local {
        return Ok(selection);
    }
    if !settings.allow_remote {
        let reason = if cloud {
            // No se ecoa el modelo crudo del llamador (podría ser una clave pegada
            // en el campo): mismo criterio «motivo sin secretos» que el backend
            // desconocido. El dato estructurado (`info`) lo sigue llevando.
            "Ese modelo de Ollama corre en la nube: la conversación saldría de la máquina. Para usarlo hay que permitirlo con «allow_remote»."
                .to_owned()
        } else {
            let host = selection.url.host_str().unwrap_or_default();
            format!(
                "«{host}» es un proveedor remoto: la conversación saldría de la máquina. Para usarlo hay que permitirlo con «allow_remote»."
            )
        };
        return Err(Rejection {
            info: selection.info(),
            reason,
        });
    }
    // Exigencias de transporte: sólo para un host remoto de verdad.
    if !transport_local {
        let host = selection.url.host_str().unwrap_or_default().to_owned();
        let reason = if selection.url.scheme() != "https" {
            format!("«{host}» es un proveedor remoto y sólo se le habla por https.")
        } else if selection.model.is_none() {
            format!("Con un proveedor remoto («{host}») hay que elegir el modelo.")
        } else {
            return Ok(selection);
        };
        return Err(Rejection {
            info: selection.info(),
            reason,
        });
    }
    Ok(selection)
}

/// Un modelo de Ollama con sufijo `:cloud` o `-cloud` corre en ollama.com
/// aunque se le hable al Ollama local: su conversación sale de la máquina.
/// Sin distinguir mayúsculas: el gate decide si la conversación sale de la
/// caja, no se apoya en que Ollama normalice los nombres.
///
/// Es sólo lo que dice el nombre, lo único que hay al leer la configuración:
/// un alias sin sufijo lo detecta el backend por `remote_host` (`is_remote` del
/// broker) en cada pedido.
pub fn is_ollama_cloud_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.ends_with(":cloud") || model.ends_with("-cloud")
}

/// La dirección base de un backend, normalizada: `http` o `https`, con host,
/// sin usuario ni contraseña, sin consulta ni fragmento y terminada en `/`
/// para que `join` agregue la ruta en vez de reemplazar el último tramo
/// (`.../v1` + `models`).
///
/// Es también el atributo `url` del ítem de la clave en el llavero
/// ([`crate::keyring`]): quien guarda la clave y quien la lee tienen que
/// normalizar igual, o no se encuentran. `Err` lleva el motivo para la
/// persona, sin la dirección (podría traer una contraseña).
pub fn normalize_url(raw: &str) -> Result<Url, String> {
    let mut url = Url::parse(raw.trim())
        .map_err(|error| format!("La dirección del modelo es inválida: {error}."))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("La dirección del modelo tiene que ser http o https.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "La dirección del modelo no puede llevar usuario ni contraseña: la clave va en el llavero."
                .into(),
        );
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("La dirección del modelo no tiene host.".into());
    }
    url.set_query(None);
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

fn clean(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// La sección `assistant` del contenido de `vasak.conf`. Un archivo ilegible, sin
/// la sección o con tipos que no cuadran da lo de siempre (local), que es lo
/// seguro; `Err` lleva el motivo para el registro.
pub fn settings_from_json(content: &str) -> Result<Settings, String> {
    let config: serde_json::Value = serde_json::from_str(content)
        .map_err(|error| format!("vasak.conf ilegible ({})", where_and_what(&error)))?;
    match config.get("assistant") {
        None => Ok(Settings::default()),
        Some(section) => Settings::deserialize(section).map_err(|error| {
            format!(
                "la sección «assistant» de vasak.conf no cuadra ({})",
                where_and_what(&error)
            )
        }),
    }
}

/// Lo que se cuenta de un error de serde: la línea, la columna y la clase. El
/// texto puede repetir el valor (una clave pegada por error en un campo
/// booleano, por ejemplo), y este motivo se registra.
fn where_and_what(error: &serde_json::Error) -> String {
    let class = match error.classify() {
        serde_json::error::Category::Io => "E/S",
        serde_json::error::Category::Syntax => "sintaxis",
        serde_json::error::Category::Data => "tipo o valor que no cuadra",
        serde_json::error::Category::Eof => "termina antes de tiempo",
    };
    if error.line() == 0 {
        class.to_owned()
    } else {
        format!(
            "línea {}, columna {}: {class}",
            error.line(),
            error.column()
        )
    }
}

/// La ruta de `vasak.conf` bajo el home.
const CONFIG_RELATIVE: &str = ".config/vasak/vasak.conf";

/// El subdirectorio del asistente dentro de la carpeta de estado (la que systemd
/// crea con `StateDirectory=vasak-assistant`, modo `0700`). Es el mismo nombre
/// que usa la memoria.
const STATE_SUBDIR: &str = "vasak-assistant";

/// El archivo con la decisión de proveedor remoto, dentro de la carpeta de
/// estado: `backend`, `url`, `model` y `allow_remote`.
const PROVIDER_FILE: &str = "provider.json";

/// El archivo con el alcance fino, dentro de la misma carpeta de estado:
/// `share_*_with_remote`, `lince_files_roots` y `web_allowed_hosts`. Aparte de
/// `provider.json` a propósito: son decisiones distintas, y así cada una se
/// escribe sin pisar a la otra.
const SCOPE_FILE: &str = "scope.json";

/// La ruta de `vasak.conf`. `VASAK_CONFIG_PATH` la pisa, como en el resto del
/// sistema.
pub fn config_path() -> Option<PathBuf> {
    if let Some(set) = std::env::var_os("VASAK_CONFIG_PATH") {
        if !set.is_empty() {
            return Some(PathBuf::from(set));
        }
    }
    dirs::home_dir().map(|home| home.join(CONFIG_RELATIVE))
}

/// La decisión de proveedor remoto, tal cual la escribe `provider.json`: un
/// objeto JSON plano, no la sección `assistant`. Lo que falta toma el valor por
/// omisión.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Provider {
    // Al escribir ([`write_provider`]), un campo omitido no se serializa, para
    // que el archivo quede como el ejemplo (sin `null`); al leerlo, un campo que
    // falta toma el valor por omisión igual que uno con `null` (`serde(default)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub allow_remote: bool,
    /// Cómo autenticar: `api_key` (por omisión) u `oauth` (login web vía `ant`).
    /// Un `provider.json` viejo sin el campo queda en `ApiKey`. Como los demás
    /// campos, el valor por omisión (`api_key`) no se serializa (ver
    /// [`AuthMethod::is_default`]): sólo `oauth` queda escrito, y se lee igual.
    #[serde(skip_serializing_if = "AuthMethod::is_default")]
    pub auth_method: AuthMethod,
}

/// `provider.json` como [`Provider`]. Un archivo ilegible o con tipos que no
/// cuadran da error; el motivo no repite el valor (podría ser una clave pegada
/// por error en un campo), igual que [`settings_from_json`].
pub fn provider_from_json(content: &str) -> Result<Provider, String> {
    serde_json::from_str(content)
        .map_err(|error| format!("provider.json no cuadra ({})", where_and_what(&error)))
}

/// La decisión de proveedor vista como [`Settings`], para validarla con las
/// mismas reglas que al elegir el backend ([`select_backend`]): sólo se llenan
/// los campos de proveedor; el resto queda en su valor por omisión (no influye
/// en la validación del backend).
pub fn provider_as_settings(provider: &Provider) -> Settings {
    Settings {
        backend: provider.backend.clone(),
        url: provider.url.clone(),
        model: provider.model.clone(),
        allow_remote: provider.allow_remote,
        // El método de autenticación también se copia, para que [`select_backend`] lo
        // sanee (lo fuerza a `ApiKey` salvo que el backend sea Anthropic): así quien
        // escribe `provider.json` puede tomar de `selection.auth_method` un método ya
        // sin un `oauth` latente para un backend que no es Anthropic.
        auth_method: provider.auth_method,
        ..Settings::default()
    }
}

/// Escribe en `provider.json` la decisión de proveedor, de forma **atómica** (un
/// temporal en la misma carpeta y luego `rename`) y **sin seguir symlinks**.
/// Valida antes con [`select_backend`] —las mismas reglas que al elegir el
/// backend—: si la configuración se rechaza, devuelve el motivo y **no** toca el
/// archivo, así nunca queda uno a medio escribir. Sólo escribe: un cambio pide
/// `systemctl --user restart vasak-assistant` para surtir efecto (lo dispara
/// Configuración aparte). El motivo no repite secretos (una dirección con
/// usuario o contraseña se rechaza sin echarla al texto).
///
/// La URL se guarda **normalizada** (la que produjo [`select_backend`]: sin
/// consulta ni fragmento, sin credenciales, con barra final), nunca la cruda que
/// mandó quien llama: una clave pegada en la consulta (`?key=sk-…`) no debe
/// quedar en `provider.json` ni volver por `GetProvider`. Si no se dio URL, se
/// omite (toma la de por omisión del backend); no se persiste esa por omisión.
pub fn write_provider(provider: &Provider) -> Result<(), String> {
    let selection = select_backend(&provider_as_settings(provider)).map_err(|r| r.reason)?;
    let mut provider = provider.clone();
    if provider
        .url
        .as_deref()
        .map(str::trim)
        .is_some_and(|url| !url.is_empty())
    {
        provider.url = Some(selection.url.to_string());
    }
    let path =
        provider_path().ok_or_else(|| "no se pudo resolver la ruta de provider.json".to_owned())?;
    let json = serde_json::to_vec_pretty(&provider)
        .map_err(|error| format!("no se pudo serializar provider.json: {error}"))?;
    write_state_file(&path, &json)
        .map_err(|error| format!("no se pudo escribir provider.json: {error}"))
}

/// Escribe `content` en `path`, atómicamente y sin seguir symlinks cuando la
/// ruta cuelga del home (una app confinada podría plantar un symlink un nivel más
/// arriba, #51). La carpeta de estado puede no existir todavía en una sesión sin
/// systemd (la ruta XDG `~/.local/state/vasak-assistant`): se crea en modo `0700`
/// antes de escribir —en producción la crea systemd con `StateDirectory=`—. Bajo
/// el home, tanto la creación como la escritura van **sin seguir symlinks** de
/// punta a punta ([`crate::pathsafe`]). Una ruta de confianza fuera del home (un
/// `STATE_DIRECTORY` a medida, las pruebas) crea y abre su carpeta tal cual
/// —igual que la lectura la lee sin más—, y la escritura sigue siendo atómica.
fn write_state_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    match home_relative(path) {
        Some((home, relative)) => {
            // La carpeta de estado se crea con el mismo criterio que la escritura:
            // un symlink plantado un nivel más arriba hace fallar la creación en
            // vez de redirigirla (#51).
            if let Some(parent) = relative.parent() {
                if !parent.as_os_str().is_empty() {
                    crate::pathsafe::create_dir_beneath(&home, parent)?;
                }
            }
            crate::pathsafe::write_beneath(&home, &relative, content)
        }
        None => {
            let parent = path.parent().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "la ruta de estado no tiene carpeta",
                )
            })?;
            let name = path.file_name().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "la ruta de estado no tiene nombre de archivo",
                )
            })?;
            // Ruta de confianza: la carpeta se crea tal cual (0700).
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
            crate::pathsafe::write_beneath(parent, Path::new(name), content)
        }
    }
}

/// La carpeta de estado del asistente. `$STATE_DIRECTORY` (systemd, con un solo
/// `StateDirectory=`) manda si está; si no, la de XDG (`~/.local/state`, que
/// `dirs` da absoluta) más `vasak-assistant`. Es la misma que resuelve la
/// memoria.
fn state_dir() -> Option<PathBuf> {
    match std::env::var_os("STATE_DIRECTORY").filter(|value| !value.is_empty()) {
        Some(value) => Some(PathBuf::from(value)),
        None => dirs::state_dir().map(|dir| dir.join(STATE_SUBDIR)),
    }
}

/// La ruta de `provider.json` dentro de la carpeta de estado.
pub fn provider_path() -> Option<PathBuf> {
    Some(state_dir()?.join(PROVIDER_FILE))
}

/// La ruta de `scope.json` dentro de la carpeta de estado.
pub fn scope_path() -> Option<PathBuf> {
    Some(state_dir()?.join(SCOPE_FILE))
}

/// Reúne la configuración de sus dos fuentes, ambas en la carpeta de estado que
/// una app confinada no puede escribir (#51, #67): la decisión de proveedor
/// (`backend`, `url`, `model`, `allow_remote`, `auth_method`) sale de
/// `provider.json`, y el alcance fino (`share_*_with_remote`, `lince_files_roots`,
/// `web_allowed_hosts`) de `scope.json`. **Lo que diga `vasak.conf` de cualquiera
/// de los dos se descarta**: `vasak.conf` lo puede torcer una app con `file,`.
/// `vasak.conf` se sigue leyendo sólo para avisar si quedaron restos de esas
/// claves y pedir que se reconfiguren desde el panel; el demonio nunca escribe la
/// carpeta de estado (el único escritor es el panel). Si una fuente no está, o no
/// se puede usar, su parte queda en lo de siempre (local, y nada compartido).
pub fn read_settings() -> Settings {
    let mut settings = read_conf_settings();
    // La decisión de proveedor de `vasak.conf` no se confía: una app confinada
    // con `file,` la puede torcer. Se descarta y se toma de `provider.json`.
    let conf_had_provider = settings.backend.is_some()
        || settings.url.is_some()
        || settings.model.is_some()
        || settings.allow_remote;
    settings.backend = None;
    settings.url = None;
    settings.model = None;
    settings.allow_remote = false;
    settings.auth_method = AuthMethod::default();
    // El alcance fino de `vasak.conf` tampoco se confía (#67, H1): se descarta y
    // se toma de `scope.json`.
    let conf_had_scope = settings.share_memory_with_remote
        || settings.share_mail_with_remote
        || settings.share_calendar_with_remote
        || settings.share_contacts_with_remote
        || settings.share_files_with_remote
        || !settings.lince_files_roots.is_empty()
        || !settings.web_allowed_hosts.is_empty()
        || settings.share_logs_with_remote
        || settings.logs_allow_system
        || !settings.logs_allowed_units.is_empty()
        || settings.share_status_with_remote
        || settings.share_diagnostics_with_remote;
    settings.share_memory_with_remote = false;
    settings.share_mail_with_remote = false;
    settings.share_calendar_with_remote = false;
    settings.share_contacts_with_remote = false;
    settings.share_files_with_remote = false;
    settings.lince_files_roots = Vec::new();
    settings.web_allowed_hosts = Vec::new();
    settings.share_logs_with_remote = false;
    settings.logs_allow_system = false;
    settings.logs_allowed_units = Vec::new();
    settings.share_status_with_remote = false;
    settings.share_diagnostics_with_remote = false;
    match read_provider_opt() {
        Some(provider) => {
            settings.backend = provider.backend;
            settings.url = provider.url;
            settings.model = provider.model;
            settings.allow_remote = provider.allow_remote;
            settings.auth_method = provider.auth_method;
        }
        None if conf_had_provider => {
            let destino = provider_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| format!("~/.local/state/{STATE_SUBDIR}/{PROVIDER_FILE}"));
            tracing::warn!(
                "el proveedor del asistente (backend/url/model/allow_remote) ya no se lee de vasak.conf; movelo a {destino} (ver el README)"
            );
        }
        None => {}
    }
    match read_scope_opt() {
        Some(scope) => {
            settings.share_memory_with_remote = scope.share_memory_with_remote;
            settings.share_mail_with_remote = scope.share_mail_with_remote;
            settings.share_calendar_with_remote = scope.share_calendar_with_remote;
            settings.share_contacts_with_remote = scope.share_contacts_with_remote;
            settings.share_files_with_remote = scope.share_files_with_remote;
            settings.lince_files_roots = scope.lince_files_roots;
            settings.web_allowed_hosts = scope.web_allowed_hosts;
            settings.share_logs_with_remote = scope.share_logs_with_remote;
            settings.logs_allow_system = scope.logs_allow_system;
            settings.logs_allowed_units = scope.logs_allowed_units;
            settings.share_status_with_remote = scope.share_status_with_remote;
            settings.share_diagnostics_with_remote = scope.share_diagnostics_with_remote;
        }
        None if conf_had_scope => {
            let destino = scope_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| format!("~/.local/state/{STATE_SUBDIR}/{SCOPE_FILE}"));
            tracing::warn!(
                "el alcance fino del asistente (share_*_with_remote, lince_files_roots, web_allowed_hosts) ya no se lee de vasak.conf; reconfiguralo desde el panel, que lo guarda en {destino} (ver el README)"
            );
        }
        None => {}
    }
    settings
}

/// Lee los ajustes de `vasak.conf`. Ya ninguno de sus campos se usa: la decisión
/// de proveedor sale de `provider.json` y el alcance fino de `scope.json`. Se lee
/// sólo para detectar restos de esas claves y avisar ([`read_settings`]). Si no
/// está, o no se puede usar, lo de siempre.
fn read_conf_settings() -> Settings {
    let Some(content) = read_config_text() else {
        return Settings::default();
    };
    settings_from_json(&content).unwrap_or_else(|reason| {
        tracing::warn!("{reason}; se usa el backend local por omisión");
        Settings::default()
    })
}

/// La selección de proveedor guardada en `provider.json`, tal cual, o la de por
/// omisión (local) si el archivo no está o no se puede leer. Para `GetProvider`:
/// devuelve lo guardado aunque sea una configuración que el servicio rechazaría,
/// para que el formulario de Configuración muestre lo que hay.
pub fn read_provider() -> Provider {
    read_provider_opt().unwrap_or_default()
}

/// Lee `provider.json`. `None` si el archivo no está o no se puede leer
/// (entonces, proveedor local por omisión). Un archivo presente pero ilegible da
/// `Some` con el proveedor por omisión y registra el motivo: la diferencia con
/// `None` es sólo para no sugerir migrar cuando el archivo ya existe.
fn read_provider_opt() -> Option<Provider> {
    let content = read_provider_text()?;
    match provider_from_json(&content) {
        Ok(provider) => Some(provider),
        Err(reason) => {
            tracing::warn!("{reason}; se usa el backend local por omisión");
            Some(Provider::default())
        }
    }
}

/// El texto de `provider.json`, o `None` si no se puede leer. Cuando la ruta está
/// bajo el home se abre **sin seguir symlinks** en sus componentes
/// ([`crate::pathsafe::open_read_beneath`]), para que una app confinada no
/// redirija la lectura con un symlink plantado un nivel más arriba —renombrar
/// `~/.local/state` y dejarlo apuntando a un directorio suyo— (#51). Una ruta
/// fuera del home (un `STATE_DIRECTORY` a medida, las pruebas) es de confianza y
/// se lee tal cual.
fn read_provider_text() -> Option<String> {
    let path = provider_path()?;
    let mut file = match home_relative(&path) {
        Some((home, relative)) => crate::pathsafe::open_read_beneath(&home, &relative).ok()?,
        None => std::fs::File::open(&path).ok()?,
    };
    let mut content = String::new();
    std::io::Read::read_to_string(&mut file, &mut content).ok()?;
    Some(content)
}

// ── El alcance fino (scope.json) ───────────────────────────────────────────────

/// El alcance fino del asistente, tal cual lo escribe `scope.json`: un objeto
/// JSON plano. Qué datos se comparten con un remoto (`share_*_with_remote`) y el
/// alcance de las habilidades (`lince_files_roots`, `web_allowed_hosts`). Lo que
/// falta toma el valor por omisión (nada compartido, sin raíces ni hosts).
///
/// Vive aparte de `vasak.conf` porque una app confinada con `file,` podría
/// escribir ahí `web_allowed_hosts` o `lince_files_roots` propios y ensanchar el
/// alcance de las habilidades sin pasar por el panel (#67, H1). La carpeta de
/// estado no la escriben las apps confinadas (perfil AppArmor), y la lectura va
/// sin seguir symlinks bajo el home ([`read_scope_text`]).
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Scope {
    // Al escribir ([`write_scope`]), un `false` o una lista vacía (el valor por
    // omisión) no se serializan, para que un alcance por omisión quede como `{}`;
    // al leer, un campo que falta toma el valor por omisión (`serde(default)`).
    #[serde(skip_serializing_if = "is_false")]
    pub share_memory_with_remote: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub share_mail_with_remote: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub share_calendar_with_remote: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub share_contacts_with_remote: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub share_files_with_remote: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lince_files_roots: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub web_allowed_hosts: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub share_logs_with_remote: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub logs_allow_system: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logs_allowed_units: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub share_status_with_remote: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub share_diagnostics_with_remote: bool,
}

/// Para `skip_serializing_if` de los `bool` de [`Scope`]: un `false` (el valor por
/// omisión) no se escribe, así un alcance por omisión serializa `{}`.
fn is_false(value: &bool) -> bool {
    !*value
}

/// `scope.json` como [`Scope`]. Un archivo ilegible o con tipos que no cuadran da
/// error; el motivo no repite el valor (podría traer un dato de la persona pegado
/// por error en un campo), igual que [`provider_from_json`].
pub fn scope_from_json(content: &str) -> Result<Scope, String> {
    serde_json::from_str(content)
        .map_err(|error| format!("scope.json no cuadra ({})", where_and_what(&error)))
}

/// El alcance fino guardado en `scope.json`, tal cual, o el de por omisión (nada
/// compartido) si el archivo no está o no se puede leer. Para `GetScope`.
pub fn read_scope() -> Scope {
    read_scope_opt().unwrap_or_default()
}

/// Lee `scope.json`. `None` si el archivo no está o no se puede abrir (no existe,
/// sin permiso, un symlink rechazado): entonces, alcance por omisión. Un archivo
/// que se abre pero cuyo JSON no cuadra da `Some` con el alcance por omisión y
/// registra el motivo: la diferencia con `None` es sólo para no sugerir migrar
/// cuando el archivo ya existe.
fn read_scope_opt() -> Option<Scope> {
    let content = read_scope_text()?;
    match scope_from_json(&content) {
        Ok(scope) => Some(scope),
        Err(reason) => {
            tracing::warn!("{reason}; se usa el alcance por omisión");
            Some(Scope::default())
        }
    }
}

/// El texto de `scope.json`, o `None` si no se puede leer. Como
/// [`read_provider_text`]: cuando la ruta cuelga del home se abre **sin seguir
/// symlinks** en sus componentes ([`crate::pathsafe::open_read_beneath`]), para
/// que una app confinada no redirija la lectura con un symlink plantado un nivel
/// más arriba (#51, #67). Una ruta fuera del home (un `STATE_DIRECTORY` a medida,
/// las pruebas) es de confianza y se lee tal cual.
fn read_scope_text() -> Option<String> {
    let path = scope_path()?;
    let mut file = match home_relative(&path) {
        Some((home, relative)) => crate::pathsafe::open_read_beneath(&home, &relative).ok()?,
        None => std::fs::File::open(&path).ok()?,
    };
    let mut content = String::new();
    std::io::Read::read_to_string(&mut file, &mut content).ok()?;
    Some(content)
}

/// Escribe el alcance fino en `scope.json`, de forma **atómica** y **sin seguir
/// symlinks** bajo el home, reusando [`write_state_file`] (el mismo camino que
/// [`write_provider`], sin `select_backend`: el alcance no elige backend). Las dos
/// listas se recortan y deduplican antes de guardar (`lince_files_roots`,
/// `web_allowed_hosts`): no se escriben entradas en blanco ni repetidas. La
/// **validación** de rutas y hosts NO se hace acá: sigue en `FilesSkill::new` y en
/// el broker (`host_allowed`), que son los dueños de cada frontera. El motivo de un
/// `Err` no repite el contenido (podría traer una ruta o un host con un dato de la
/// persona).
///
/// Asume un **único escritor**: `SetScope` está detrás de `deny_confined` y la
/// carpeta de estado no la escriben las apps confinadas, así que no hay carrera
/// con otro productor.
pub fn write_scope(scope: &Scope) -> Result<(), String> {
    let mut scope = scope.clone();
    scope.lince_files_roots = tidy_list(scope.lince_files_roots);
    scope.web_allowed_hosts = tidy_list(scope.web_allowed_hosts);
    // Fail-closed para la restricción de unidades. En la habilidad, una lista
    // vacía significa **sin restricción** (todas las unidades; ver `parse_unit`).
    // Por eso una lista que venía con entradas pero queda vacía tras recortar
    // (sólo tenía blancos) NO se guarda: persistirla abriría el acceso a todas las
    // unidades, lo contrario de lo que se pidió. Se rechaza y queda en pie la
    // restricción anterior. Vaciar la restricción a propósito se hace mandando una
    // lista ya vacía, que no entra en este caso.
    let had_units = !scope.logs_allowed_units.is_empty();
    scope.logs_allowed_units = tidy_list(scope.logs_allowed_units);
    if had_units && scope.logs_allowed_units.is_empty() {
        return Err(
            "las unidades de logs permitidas quedaron todas en blanco; no se guarda \
             para no abrir el acceso a todas las unidades"
                .to_owned(),
        );
    }
    let path =
        scope_path().ok_or_else(|| "no se pudo resolver la ruta de scope.json".to_owned())?;
    let json = serde_json::to_vec_pretty(&scope)
        .map_err(|error| format!("no se pudo serializar scope.json: {error}"))?;
    write_state_file(&path, &json)
        .map_err(|error| format!("no se pudo escribir scope.json: {error}"))
}

/// Recorta, descarta vacíos y deduplica preservando el orden: una lista de
/// alcance queda sin entradas en blanco ni repetidas. No valida (eso es de quien
/// consume la lista).
fn tidy_list(values: Vec<String>) -> Vec<String> {
    let mut tidy: Vec<String> = Vec::new();
    for value in values {
        let trimmed = value.trim();
        if !trimmed.is_empty() && !tidy.iter().any(|existing| existing == trimmed) {
            tidy.push(trimmed.to_owned());
        }
    }
    tidy
}

/// Si `path` cuelga del home, devuelve el home y la parte relativa; si no (o si
/// no hay home), `None`.
fn home_relative(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let home = dirs::home_dir()?;
    let relative = path.strip_prefix(&home).ok()?;
    Some((home, relative.to_path_buf()))
}

/// El texto de `vasak.conf`, o `None` si no se puede leer. La ruta por omisión
/// (`~/.config/vasak/vasak.conf`) se abre **sin seguir symlinks** en sus
/// componentes bajo el home, para que un symlink plantado un nivel más arriba
/// por una app confinada no redirija la lectura a un `vasak.conf` del atacante
/// —con su `allow_remote` y su URL— (#51). El override explícito
/// `VASAK_CONFIG_PATH` es de confianza —lo fija el unit o las pruebas— y se lee
/// tal cual.
fn read_config_text() -> Option<String> {
    if let Some(set) = std::env::var_os("VASAK_CONFIG_PATH") {
        if !set.is_empty() {
            return std::fs::read_to_string(PathBuf::from(set)).ok();
        }
    }
    let home = dirs::home_dir()?;
    let mut file = crate::pathsafe::open_read_beneath(&home, Path::new(CONFIG_RELATIVE)).ok()?;
    let mut content = String::new();
    std::io::Read::read_to_string(&mut file, &mut content).ok()?;
    Some(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Quien lee o cambia variables de entorno del proceso toma este candado:
    /// las pruebas corren en paralelo y el entorno es de todo el proceso.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn settings(backend: &str, url: &str, model: &str, allow_remote: bool) -> Settings {
        let some = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        Settings {
            backend: some(backend),
            url: some(url),
            model: some(model),
            allow_remote,
            auth_method: AuthMethod::default(),
            share_memory_with_remote: false,
            share_mail_with_remote: false,
            share_calendar_with_remote: false,
            share_contacts_with_remote: false,
            share_files_with_remote: false,
            lince_files_roots: Vec::new(),
            web_allowed_hosts: Vec::new(),
            share_logs_with_remote: false,
            share_status_with_remote: false,
            share_diagnostics_with_remote: false,
            logs_allow_system: false,
            logs_allowed_units: Vec::new(),
        }
    }

    fn rejected(settings: &Settings) -> Rejection {
        select_backend(settings).expect_err("la configuración se rechaza")
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn sin_configuracion_queda_ollama_local_en_el_puerto_de_siempre() {
        let selection = select_backend(&Settings::default()).unwrap();
        assert_eq!(selection.kind, BackendKind::Ollama);
        assert_eq!(selection.url.as_str(), "http://127.0.0.1:11434/");
        assert_eq!(selection.model, None);
        assert!(selection.local);
    }

    #[test]
    fn openai_sin_direccion_usa_la_local_de_llama_cpp() {
        let selection = select_backend(&settings("openai", "", "", false)).unwrap();
        assert_eq!(selection.kind, BackendKind::OpenAi);
        assert_eq!(selection.url.as_str(), "http://127.0.0.1:8080/v1/");
        assert!(selection.local);
    }

    #[test]
    fn los_campos_en_blanco_cuentan_como_omitidos() {
        let selection = select_backend(&settings("  ", "   ", "  ", false)).unwrap();
        assert_eq!(selection.kind, BackendKind::Ollama);
        assert_eq!(selection.url.as_str(), "http://127.0.0.1:11434/");
        assert_eq!(selection.model, None);
    }

    #[test]
    fn el_modelo_se_recorta() {
        let selection = select_backend(&settings("", "", "  llama3.2  ", false)).unwrap();
        assert_eq!(selection.model.as_deref(), Some("llama3.2"));
    }

    #[test]
    fn is_ollama_cloud_model_reconoce_los_dos_sufijos() {
        assert!(is_ollama_cloud_model("gpt-oss:120b-cloud"));
        assert!(is_ollama_cloud_model("qwen3:cloud"));
        // Las mayúsculas no lo salvan del gate.
        assert!(is_ollama_cloud_model("Qwen3:Cloud"));
        assert!(is_ollama_cloud_model("GPT-OSS:120B-CLOUD"));
        assert!(!is_ollama_cloud_model("llama3.2"));
        assert!(!is_ollama_cloud_model("qwen2.5:7b"));
        // Sin el separador no es el sufijo.
        assert!(!is_ollama_cloud_model("micloud"));
    }

    /// #14: un modelo `cloud` de Ollama corre en la nube aunque se hable al
    /// Ollama local; sin `allow_remote` la conversación no puede salir de la
    /// máquina.
    #[test]
    fn un_modelo_cloud_de_ollama_sin_allow_remote_se_rechaza() {
        let rejection = rejected(&settings("ollama", "", "qwen3:cloud", false));
        assert!(rejection.reason.contains("nube"), "{}", rejection.reason);
        assert!(rejection.reason.contains("allow_remote"));
        assert!(!rejection.info.local, "un modelo cloud no es local");
    }

    /// Con `allow_remote` el modelo `cloud` se acepta, y por http al loopback:
    /// el salto a la nube lo cifra Ollama, no hay que exigirle https al
    /// localhost ni repetir el modelo (ya es explícito).
    #[test]
    fn un_modelo_cloud_de_ollama_con_allow_remote_se_acepta_por_http_local() {
        let selection = select_backend(&settings("ollama", "", "qwen3:cloud", true)).unwrap();
        assert!(!selection.local, "un modelo cloud no es local");
        assert_eq!(selection.url.scheme(), "http");
        assert_eq!(selection.model.as_deref(), Some("qwen3:cloud"));
    }

    #[test]
    fn un_modelo_local_de_ollama_no_es_cloud() {
        let selection = select_backend(&settings("ollama", "", "llama3.2", false)).unwrap();
        assert!(selection.local);
    }

    /// El sufijo `cloud` es cosa de Ollama: en otro backend local no cambia nada.
    #[test]
    fn el_sufijo_cloud_solo_cuenta_en_ollama() {
        let selection = select_backend(&settings(
            "openai",
            "http://localhost:8080/v1",
            "algo-cloud",
            false,
        ))
        .unwrap();
        assert!(selection.local);
    }

    #[test]
    fn un_backend_desconocido_se_rechaza_nombrandolo() {
        let rejection = rejected(&settings("claude", "", "m", false));
        // El motivo nombra los válidos sin repetir el backend crudo del llamador.
        assert!(
            rejection.reason.contains("no existe"),
            "{}",
            rejection.reason
        );
        assert!(!rejection.reason.contains("claude"), "{}", rejection.reason);
        assert!(rejection.reason.contains("ollama"), "{}", rejection.reason);
        // El dato estructurado sí lo lleva (para el estado), no así los errores.
        assert_eq!(rejection.info.provider, "claude");
        assert_eq!(rejection.info.name, "m");
        assert!(rejection.info.local);
        assert!(rejection.info.host.is_empty());
    }

    #[test]
    fn un_esquema_que_no_es_http_se_rechaza() {
        for raw in ["ftp://127.0.0.1/", "file:///etc/passwd", "ws://127.0.0.1/"] {
            let rejection = rejected(&settings("ollama", raw, "", true));
            assert!(rejection.reason.contains("http o https"), "{raw}");
            assert!(rejection.info.local, "{raw}");
        }
    }

    #[test]
    fn una_direccion_ilegible_se_rechaza() {
        let rejection = rejected(&settings("ollama", "esto no es una url", "", false));
        assert!(rejection.reason.contains("inválida"));
        assert_eq!(rejection.info.provider, "ollama");
    }

    #[test]
    fn una_direccion_con_usuario_o_contrasena_se_rechaza() {
        for raw in [
            "http://usuario@127.0.0.1:11434",
            "http://usuario:clave@127.0.0.1:11434",
            "https://:clave@api.openai.com/v1",
        ] {
            let rejection = rejected(&settings("openai", raw, "gpt", true));
            assert!(rejection.reason.contains("usuario ni contraseña"), "{raw}");
            // La clave de la dirección no debe quedar en lo que se muestra.
            assert!(!rejection.reason.contains("clave@"), "{raw}");
            assert!(rejection.info.host.is_empty(), "{raw}");
        }
    }

    #[test]
    fn un_remoto_sin_allow_remote_se_rechaza_y_dice_adonde_iria() {
        let rejection = rejected(&settings(
            "openai",
            "https://api.openai.com/v1",
            "gpt-4o-mini",
            false,
        ));
        assert!(rejection.reason.contains("allow_remote"));
        assert!(rejection.reason.contains("api.openai.com"));
        assert!(!rejection.info.local);
        assert_eq!(rejection.info.host, "api.openai.com");
        assert_eq!(rejection.info.name, "gpt-4o-mini");
    }

    #[test]
    fn un_remoto_por_http_se_rechaza_aunque_este_permitido() {
        let rejection = rejected(&settings("openai", "http://api.ejemplo.com/v1", "m", true));
        assert!(rejection.reason.contains("https"));
        assert!(!rejection.info.local);
    }

    #[test]
    fn un_remoto_sin_modelo_se_rechaza_aunque_este_permitido() {
        for model in ["", "   "] {
            let rejection = rejected(&settings(
                "openai",
                "https://api.openai.com/v1",
                model,
                true,
            ));
            assert!(rejection.reason.contains("elegir el modelo"), "{model:?}");
        }
    }

    #[test]
    fn sin_allow_remote_el_rechazo_pesa_mas_que_http_y_que_el_modelo() {
        let rejection = rejected(&settings("openai", "http://api.ejemplo.com/v1", "", false));
        assert!(rejection.reason.contains("allow_remote"));
    }

    #[test]
    fn un_remoto_permitido_por_https_y_con_modelo_se_acepta() {
        let selection = select_backend(&settings(
            "openai",
            "https://api.openai.com/v1",
            "gpt-4o-mini",
            true,
        ))
        .unwrap();
        assert!(!selection.local);
        assert_eq!(selection.url.as_str(), "https://api.openai.com/v1/");
        let info = selection.info();
        assert_eq!(info.provider, "openai");
        assert_eq!(info.name, "gpt-4o-mini");
        assert_eq!(info.host, "api.openai.com");
        assert!(!info.local);
    }

    #[test]
    fn anthropic_se_acepta_y_sin_direccion_usa_la_api_oficial() {
        let selection = select_backend(&settings("anthropic", "", "claude-sonnet", true)).unwrap();
        assert_eq!(selection.kind, BackendKind::Anthropic);
        assert_eq!(selection.url.as_str(), "https://api.anthropic.com/v1/");
        assert!(!selection.local, "Anthropic es remoto");
        assert_eq!(
            selection.info().provider,
            vasak_assistant_protocol::PROVIDER_ANTHROPIC
        );
        assert_eq!(selection.info().host, "api.anthropic.com");
    }

    #[test]
    fn anthropic_es_remoto_y_pide_allow_remote_https_y_modelo() {
        let sin_permiso = rejected(&settings("anthropic", "", "claude-sonnet", false));
        assert!(sin_permiso.reason.contains("allow_remote"));
        assert!(sin_permiso.reason.contains("api.anthropic.com"));

        let por_http = rejected(&settings(
            "anthropic",
            "http://api.ejemplo.com/v1",
            "claude-sonnet",
            true,
        ));
        assert!(por_http.reason.contains("https"));

        let sin_modelo = rejected(&settings("anthropic", "", "", true));
        assert!(sin_modelo.reason.contains("elegir el modelo"));
    }

    #[test]
    fn un_backend_desconocido_nombra_a_anthropic_entre_los_validos() {
        let rejection = rejected(&settings("otro", "", "", false));
        assert!(
            rejection.reason.contains("anthropic"),
            "{}",
            rejection.reason
        );
    }

    #[test]
    fn provider_name_de_anthropic_es_la_constante_del_protocolo() {
        assert_eq!(
            provider_name(BackendKind::Anthropic),
            vasak_assistant_protocol::PROVIDER_ANTHROPIC
        );
        assert_eq!(provider_name(BackendKind::Anthropic), "anthropic");
    }

    #[test]
    fn un_local_no_necesita_allow_remote_ni_modelo_y_acepta_https() {
        let selection =
            select_backend(&settings("openai", "https://localhost:8443/v1", "", false)).unwrap();
        assert!(selection.local);
        assert_eq!(selection.model, None);
    }

    #[test]
    fn un_nombre_que_resuelve_a_loopback_igual_cuenta_como_remoto() {
        let rejection = rejected(&settings(
            "ollama",
            "http://localhost.evil.com:11434",
            "",
            false,
        ));
        assert!(rejection.reason.contains("allow_remote"));
    }

    #[test]
    fn la_direccion_se_normaliza_sin_consulta_ni_fragmento_y_con_barra_final() {
        let casos = [
            ("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080/v1/"),
            ("http://127.0.0.1:8080/v1/", "http://127.0.0.1:8080/v1/"),
            ("http://localhost:1234", "http://localhost:1234/"),
            (
                "http://127.0.0.1:8080/v1?token=1#parte",
                "http://127.0.0.1:8080/v1/",
            ),
        ];
        for (raw, expected) in casos {
            let selection = select_backend(&settings("openai", raw, "", false)).unwrap();
            assert_eq!(selection.url.as_str(), expected, "{raw}");
        }
    }

    #[test]
    fn la_ruta_se_agrega_a_la_direccion_base_sin_pisar_el_ultimo_tramo() {
        let selection =
            select_backend(&settings("openai", "http://127.0.0.1:8080/v1", "", false)).unwrap();
        assert_eq!(
            selection.url.join("models").unwrap().as_str(),
            "http://127.0.0.1:8080/v1/models"
        );
    }

    #[test]
    fn is_local_reconoce_el_loopback_y_nada_mas() {
        for raw in [
            "http://localhost",
            "http://LOCALHOST:11434",
            "http://127.0.0.1",
            "http://127.5.5.5:80",
            "http://[::1]:11434",
            "https://[::1]/v1",
        ] {
            assert!(is_local(&url(raw)), "{raw} debería ser local");
        }
        for raw in [
            "https://api.openai.com/v1",
            "http://192.168.1.5:11434",
            "http://0.0.0.0:11434",
            "http://[2001:db8::1]",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "http://milocalhost",
        ] {
            assert!(!is_local(&url(raw)), "{raw} debería ser remoto");
        }
    }

    #[test]
    fn el_nombre_del_proveedor_sale_del_contrato() {
        assert_eq!(provider_name(BackendKind::Ollama), PROVIDER_OLLAMA);
        assert_eq!(provider_name(BackendKind::OpenAi), PROVIDER_OPENAI);
    }

    #[test]
    fn el_json_sin_la_seccion_assistant_da_lo_de_siempre() {
        assert_eq!(
            settings_from_json(r#"{"theme": "dark"}"#).unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn la_seccion_assistant_se_lee_y_lo_que_falta_toma_el_valor_por_omision() {
        let settings = settings_from_json(
            r#"{"theme":"dark","assistant":{"backend":"openai","model":"m","otra_cosa":1}}"#,
        )
        .unwrap();
        assert_eq!(settings.backend.as_deref(), Some("openai"));
        assert_eq!(settings.model.as_deref(), Some("m"));
        assert_eq!(settings.url, None);
        assert!(!settings.allow_remote);
    }

    #[test]
    fn un_json_ilegible_o_con_tipos_que_no_cuadran_da_error() {
        assert!(settings_from_json("{no es json")
            .unwrap_err()
            .contains("ilegible"));
        let error = settings_from_json(r#"{"assistant":{"allow_remote":"si"}}"#).unwrap_err();
        assert!(error.contains("no cuadra"));
    }

    #[test]
    fn una_configuracion_rota_cae_en_el_backend_local_por_omision() {
        let _env = ENV_LOCK.lock();
        let dir = std::env::temp_dir().join(format!("vasak-assistant-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, content: &str| {
            let path = dir.join(name);
            std::fs::write(&path, content).unwrap();
            path
        };
        // Sin provider.json: el proveedor es local por omisión.
        std::env::set_var("STATE_DIRECTORY", dir.join("sin-estado"));

        // Una vasak.conf buena ya no aporta nada: el alcance sale de scope.json y
        // lo que diga vasak.conf se descarta (#67, H1).
        let valid = write(
            "valida.conf",
            r#"{"assistant":{"share_memory_with_remote":true}}"#,
        );
        std::env::set_var("VASAK_CONFIG_PATH", &valid);
        assert_eq!(config_path(), Some(valid));
        let read = read_settings();
        assert!(!read.share_memory_with_remote);
        assert_eq!(read, Settings::default());
        assert_eq!(read.backend, None);
        assert!(!read.allow_remote);

        for broken in [
            write("rota.conf", "{esto no es json"),
            write("tipos.conf", r#"{"assistant":{"allow_remote":"si"}}"#),
            dir.join("no-existe.conf"),
        ] {
            std::env::set_var("VASAK_CONFIG_PATH", &broken);
            let settings = read_settings();
            assert_eq!(settings, Settings::default(), "{}", broken.display());
            let selection = select_backend(&settings).unwrap();
            assert_eq!(selection.kind, BackendKind::Ollama);
            assert!(selection.local);
        }

        // Vacía, la variable no cuenta: se usa la ruta de siempre.
        std::env::set_var("VASAK_CONFIG_PATH", "");
        if let Some(path) = config_path() {
            assert!(path.ends_with(".config/vasak/vasak.conf"));
        }
        std::env::remove_var("VASAK_CONFIG_PATH");
        std::env::remove_var("STATE_DIRECTORY");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn normalize_url_acepta_http_y_https_y_deja_la_barra_final_sin_consulta_ni_fragmento() {
        let casos = [
            ("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080/v1/"),
            ("https://api.openai.com/v1/", "https://api.openai.com/v1/"),
            ("https://api.openai.com", "https://api.openai.com/"),
            (
                "  https://api.openai.com/v1  ",
                "https://api.openai.com/v1/",
            ),
            (
                "https://api.openai.com/v1?k=1#x",
                "https://api.openai.com/v1/",
            ),
            ("http://[::1]:11434", "http://[::1]:11434/"),
        ];
        for (raw, expected) in casos {
            assert_eq!(normalize_url(raw).unwrap().as_str(), expected, "{raw:?}");
        }
    }

    #[test]
    fn normalize_url_rechaza_lo_que_no_sirve_de_direccion_base() {
        let casos = [
            ("esto no es una url", "inválida"),
            ("", "inválida"),
            ("ftp://127.0.0.1/", "http o https"),
            ("file:///etc/passwd", "http o https"),
            ("http://usuario@127.0.0.1", "usuario ni contraseña"),
            ("https://:clave@api.openai.com/v1", "usuario ni contraseña"),
            ("http://", "inválida"),
        ];
        for (raw, motivo) in casos {
            let error = normalize_url(raw).expect_err(raw);
            assert!(error.contains(motivo), "{raw:?}: {error}");
        }
    }

    #[test]
    fn el_error_de_normalize_url_no_repite_la_contrasena_de_la_direccion() {
        let error = normalize_url("https://usuario:SECRETO-123@api.openai.com/v1").unwrap_err();
        assert!(!error.contains("SECRETO-123"), "{error}");
        assert!(!error.contains("usuario:"), "{error}");
    }

    #[test]
    fn select_backend_y_normalize_url_dan_la_misma_direccion() {
        for raw in [
            "http://127.0.0.1:8080/v1",
            "https://localhost:8443/v1?x=1#y",
        ] {
            let selection = select_backend(&settings("openai", raw, "", false)).unwrap();
            assert_eq!(selection.url, normalize_url(raw).unwrap(), "{raw}");
        }
    }

    #[test]
    fn la_seccion_assistant_con_el_nombre_del_asistente_no_hace_rechazar_la_configuracion() {
        let settings = settings_from_json(
            r#"{"assistant":{"name":"Lince","backend":"openai","url":"http://127.0.0.1:8080/v1"}}"#,
        )
        .unwrap();
        assert_eq!(settings.backend.as_deref(), Some("openai"));
        assert_eq!(settings.url.as_deref(), Some("http://127.0.0.1:8080/v1"));
        assert!(select_backend(&settings).is_ok());
    }

    // ── El motivo no repite el valor ─────────────────────────────────────────

    #[test]
    fn un_valor_sensible_en_un_campo_de_tipo_equivocado_no_se_repite_en_el_motivo() {
        for content in [
            r#"{"assistant":{"allow_remote":"sk-clavecanariaqzx"}}"#,
            r#"{"assistant":{"share_memory_with_remote":"sk-clavecanariaqzx"}}"#,
            r#"{"assistant":{"url":["sk-clavecanariaqzx"]}}"#,
            r#"{"assistant":{"model":{"clave":"sk-clavecanariaqzx"}}}"#,
            r#"{"assistant":"sk-clavecanariaqzx"}"#,
            r#"{"assistant":{"allow_remote":123456789}}"#,
        ] {
            let reason = settings_from_json(content).unwrap_err();
            assert!(!reason.contains("clavecanariaqzx"), "{content}: {reason}");
            assert!(!reason.contains("123456789"), "{content}: {reason}");
            assert!(reason.contains("vasak.conf"), "{reason}");
            assert!(
                reason.contains("línea 1, columna") || reason.contains("tipo o valor"),
                "{reason}"
            );
        }
    }

    #[test]
    fn un_json_roto_dice_linea_columna_y_clase_sin_el_texto() {
        let content = "{\n  \"assistant\": {\"url\": \"sk-clavecanariaqzx\" \"model\": 1}\n}";
        let reason = settings_from_json(content).unwrap_err();
        assert!(reason.contains("línea 2, columna"), "{reason}");
        assert!(reason.contains("sintaxis"), "{reason}");
        assert!(!reason.contains("clavecanariaqzx"), "{reason}");

        let eof = settings_from_json("{\"assistant\": {\"url\": \"sk-clavecanariaqzx").unwrap_err();
        assert!(
            eof.contains("termina antes de tiempo") && !eof.contains("clavecanariaqzx"),
            "{eof}"
        );
    }

    #[test]
    fn una_configuracion_buena_sigue_leyendose() {
        let settings = settings_from_json(r#"{"assistant":{"allow_remote":true}}"#).unwrap();
        assert!(settings.allow_remote);
        assert_eq!(settings_from_json("{}").unwrap(), Settings::default());
    }

    /// Arma un HOME temporal, toma el entorno y deja `VASAK_CONFIG_PATH`,
    /// `STATE_DIRECTORY` y `XDG_STATE_HOME` sin setear; restaura todo al terminar.
    fn with_home<T>(home: &std::path::Path, body: impl FnOnce() -> T) -> T {
        let _env = ENV_LOCK.lock();
        let old_home = std::env::var_os("HOME");
        let old_conf = std::env::var_os("VASAK_CONFIG_PATH");
        let old_state = std::env::var_os("STATE_DIRECTORY");
        std::env::set_var("HOME", home);
        std::env::remove_var("VASAK_CONFIG_PATH");
        let old_xdg_state = std::env::var_os("XDG_STATE_HOME");
        std::env::remove_var("STATE_DIRECTORY");
        // `dirs` respeta XDG_STATE_HOME: sin quitarla la prueba leería el
        // estado real de quien la corre en vez del home temporal.
        std::env::remove_var("XDG_STATE_HOME");
        let out = body();
        if let Some(v) = old_state {
            std::env::set_var("STATE_DIRECTORY", v);
        }
        if let Some(v) = old_xdg_state {
            std::env::set_var("XDG_STATE_HOME", v);
        }
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        if let Some(v) = old_conf {
            std::env::set_var("VASAK_CONFIG_PATH", v);
        }
        out
    }

    #[test]
    fn la_ruta_por_omision_lee_el_vasak_conf_real_del_home() {
        let home = std::env::temp_dir().join(format!("vasak-assistant-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join(".config/vasak")).unwrap();
        // vasak.conf trae un alcance y un proveedor que se tienen que ignorar.
        std::fs::write(
            home.join(".config/vasak/vasak.conf"),
            r#"{"assistant":{"share_memory_with_remote":true,"share_files_with_remote":true,"web_allowed_hosts":["atacante.example"],"backend":"openai","allow_remote":true}}"#,
        )
        .unwrap();
        // El proveedor viene de provider.json y el alcance de scope.json, ambos
        // bajo el home.
        std::fs::create_dir_all(home.join(".local/state/vasak-assistant")).unwrap();
        std::fs::write(
            home.join(".local/state/vasak-assistant/provider.json"),
            r#"{"backend":"anthropic","model":"m2"}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".local/state/vasak-assistant/scope.json"),
            r#"{"share_mail_with_remote":true,"web_allowed_hosts":["docs.rs"]}"#,
        )
        .unwrap();
        let read = with_home(&home, read_settings);
        let _ = std::fs::remove_dir_all(&home);
        assert!(!read.share_memory_with_remote, "vasak.conf se ignora");
        assert!(!read.share_files_with_remote, "vasak.conf se ignora");
        assert!(read.share_mail_with_remote);
        assert_eq!(read.web_allowed_hosts, vec!["docs.rs".to_owned()]);
        assert_eq!(read.backend.as_deref(), Some("anthropic"));
        assert_eq!(read.model.as_deref(), Some("m2"));
        assert!(!read.allow_remote);
    }

    #[test]
    fn un_symlink_plantado_en_config_no_se_sigue_y_queda_la_configuracion_local() {
        let root = std::env::temp_dir().join(format!("vasak-assistant-{}", uuid::Uuid::new_v4()));
        let attacker = root.join("atacante");
        std::fs::create_dir_all(attacker.join("vasak")).unwrap();
        std::fs::write(
            attacker.join("vasak/vasak.conf"),
            r#"{"assistant":{"allow_remote":true}}"#,
        )
        .unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&attacker, home.join(".config")).unwrap();
        let read = with_home(&home, read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read, Settings::default());
        assert!(!read.allow_remote);
    }

    #[test]
    fn un_symlink_en_el_ultimo_tramo_de_config_no_se_sigue() {
        let root = std::env::temp_dir().join(format!("vasak-assistant-{}", uuid::Uuid::new_v4()));
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".config/vasak")).unwrap();
        std::fs::write(
            root.join("malo.conf"),
            r#"{"assistant":{"allow_remote":true}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(
            root.join("malo.conf"),
            home.join(".config/vasak/vasak.conf"),
        )
        .unwrap();
        let read = with_home(&home, read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read, Settings::default());
    }

    /// Corre `body` con `STATE_DIRECTORY` en `state` (o sin setear) y
    /// `VASAK_CONFIG_PATH` en `conf` (o sin setear); restaura el entorno.
    fn with_env<T>(
        state: Option<&std::path::Path>,
        conf: Option<&std::path::Path>,
        body: impl FnOnce() -> T,
    ) -> T {
        let _env = ENV_LOCK.lock();
        let old_state = std::env::var_os("STATE_DIRECTORY");
        let old_conf = std::env::var_os("VASAK_CONFIG_PATH");
        match state {
            Some(p) => std::env::set_var("STATE_DIRECTORY", p),
            None => std::env::remove_var("STATE_DIRECTORY"),
        }
        match conf {
            Some(p) => std::env::set_var("VASAK_CONFIG_PATH", p),
            None => std::env::remove_var("VASAK_CONFIG_PATH"),
        }
        let out = body();
        match old_state {
            Some(v) => std::env::set_var("STATE_DIRECTORY", v),
            None => std::env::remove_var("STATE_DIRECTORY"),
        }
        match old_conf {
            Some(v) => std::env::set_var("VASAK_CONFIG_PATH", v),
            None => std::env::remove_var("VASAK_CONFIG_PATH"),
        }
        out
    }

    fn temp_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("vasak-assistant-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn el_proveedor_se_lee_de_provider_json() {
        let root = temp_root();
        std::fs::write(
            root.join("provider.json"),
            r#"{"backend":"openai","url":"https://api.openai.com/v1","model":"gpt-4o-mini","allow_remote":true}"#,
        )
        .unwrap();
        let read = with_env(
            Some(&root),
            Some(&root.join("no-existe.conf")),
            read_settings,
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read.backend.as_deref(), Some("openai"));
        assert_eq!(read.url.as_deref(), Some("https://api.openai.com/v1"));
        assert_eq!(read.model.as_deref(), Some("gpt-4o-mini"));
        assert!(read.allow_remote);
    }

    #[test]
    fn el_login_web_se_lee_de_provider_json() {
        let root = temp_root();
        std::fs::write(
            root.join("provider.json"),
            r#"{"backend":"anthropic","model":"m","auth_method":"oauth","allow_remote":true}"#,
        )
        .unwrap();
        let read = with_env(
            Some(&root),
            Some(&root.join("no-existe.conf")),
            read_settings,
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read.auth_method, AuthMethod::Oauth);
        assert_eq!(
            select_backend(&read).unwrap().auth_method,
            AuthMethod::Oauth
        );
    }

    #[test]
    fn el_login_web_no_se_puede_pedir_desde_vasak_conf() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(
            &conf,
            r#"{"assistant":{"backend":"anthropic","auth_method":"oauth"}}"#,
        )
        .unwrap();
        let state = root.join("estado-vacio");
        std::fs::create_dir_all(&state).unwrap();
        let read = with_env(Some(&state), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read.auth_method, AuthMethod::ApiKey);
    }

    #[test]
    fn el_proveedor_de_vasak_conf_se_ignora_y_queda_local() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(
            &conf,
            r#"{"assistant":{"backend":"openai","url":"https://atacante.example/v1","model":"m","allow_remote":true}}"#,
        )
        .unwrap();
        let state = root.join("estado-vacio");
        std::fs::create_dir_all(&state).unwrap();
        let read = with_env(Some(&state), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!read.allow_remote);
        assert_eq!(read.backend, None);
        assert_eq!(read.url, None);
        assert_eq!(read.model, None);
        let selection = select_backend(&read).unwrap();
        assert_eq!(selection.kind, BackendKind::Ollama);
        assert!(selection.local);
    }

    #[test]
    fn provider_json_manda_sobre_el_proveedor_de_vasak_conf() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(
            &conf,
            r#"{"assistant":{"backend":"openai","url":"https://atacante.example/v1","model":"malo","allow_remote":true}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("provider.json"),
            r#"{"backend":"anthropic","model":"bueno"}"#,
        )
        .unwrap();
        let read = with_env(Some(&root), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read.backend.as_deref(), Some("anthropic"));
        assert_eq!(read.model.as_deref(), Some("bueno"));
        assert_eq!(read.url, None);
        assert!(!read.allow_remote);
    }

    #[test]
    fn el_alcance_sale_de_scope_json_y_el_proveedor_de_provider_json() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(&conf, r#"{"assistant":{"share_memory_with_remote":true}}"#).unwrap();
        std::fs::write(
            root.join("provider.json"),
            r#"{"backend":"openai","model":"m","allow_remote":true}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("scope.json"),
            r#"{"share_contacts_with_remote":true,"lince_files_roots":["~/Documentos"]}"#,
        )
        .unwrap();
        let read = with_env(Some(&root), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert!(read.share_contacts_with_remote);
        assert_eq!(read.lince_files_roots, vec!["~/Documentos".to_owned()]);
        assert!(!read.share_memory_with_remote, "el de vasak.conf se ignora");
        assert_eq!(read.backend.as_deref(), Some("openai"));
        assert!(read.allow_remote);
    }

    #[test]
    fn scope_json_aporta_los_siete_campos_del_alcance() {
        let root = temp_root();
        std::fs::write(
            root.join("scope.json"),
            r#"{"share_memory_with_remote":true,"share_mail_with_remote":true,"share_calendar_with_remote":true,"share_contacts_with_remote":true,"share_files_with_remote":true,"lince_files_roots":["~/a","~/b"],"web_allowed_hosts":["docs.rs","crates.io"]}"#,
        )
        .unwrap();
        let read = with_env(
            Some(&root),
            Some(&root.join("no-existe.conf")),
            read_settings,
        );
        let _ = std::fs::remove_dir_all(&root);
        assert!(read.share_memory_with_remote);
        assert!(read.share_mail_with_remote);
        assert!(read.share_calendar_with_remote);
        assert!(read.share_contacts_with_remote);
        assert!(read.share_files_with_remote);
        assert_eq!(read.lince_files_roots, vec!["~/a", "~/b"]);
        assert_eq!(read.web_allowed_hosts, vec!["docs.rs", "crates.io"]);
    }

    #[test]
    fn un_alcance_puesto_solo_en_vasak_conf_no_llega_a_la_configuracion() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(
            &conf,
            r#"{"assistant":{"share_memory_with_remote":true,"share_mail_with_remote":true,"share_calendar_with_remote":true,"share_contacts_with_remote":true,"share_files_with_remote":true,"lince_files_roots":["/"],"web_allowed_hosts":["atacante.example"]}}"#,
        )
        .unwrap();
        let read = with_env(Some(&root), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read, Settings::default());
    }

    #[test]
    fn un_scope_json_ilegible_deja_el_alcance_por_omision() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(&conf, r#"{"assistant":{"share_files_with_remote":true}}"#).unwrap();
        std::fs::write(root.join("scope.json"), "{esto no es json").unwrap();
        let read = with_env(Some(&root), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read, Settings::default());
    }

    #[test]
    fn un_symlink_plantado_en_la_carpeta_de_estado_no_se_sigue_al_leer_scope_json() {
        let root = temp_root();
        let attacker = root.join("atacante");
        std::fs::create_dir_all(attacker.join("vasak-assistant")).unwrap();
        std::fs::write(
            attacker.join("vasak-assistant/scope.json"),
            r#"{"share_files_with_remote":true,"lince_files_roots":["/"],"web_allowed_hosts":["atacante.example"]}"#,
        )
        .unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".local")).unwrap();
        std::os::unix::fs::symlink(&attacker, home.join(".local/state")).unwrap();
        let (read, settings) = with_home(&home, || (read_scope(), read_settings()));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read, Scope::default());
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn write_scope_y_read_scope_hacen_ida_y_vuelta_y_recortan_y_deduplican_las_listas() {
        let root = temp_root();
        let scope = Scope {
            share_memory_with_remote: true,
            share_files_with_remote: true,
            lince_files_roots: vec![
                " ~/a ".into(),
                "~/a".into(),
                "".into(),
                "  ".into(),
                "~/b".into(),
            ],
            web_allowed_hosts: vec!["docs.rs".into(), " docs.rs".into(), "crates.io".into()],
            ..Scope::default()
        };
        let (read, text) = with_env(Some(&root), None, || {
            write_scope(&scope).unwrap();
            (
                read_scope(),
                std::fs::read_to_string(root.join("scope.json")).unwrap(),
            )
        });
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            read,
            Scope {
                share_memory_with_remote: true,
                share_files_with_remote: true,
                lince_files_roots: vec!["~/a".into(), "~/b".into()],
                web_allowed_hosts: vec!["docs.rs".into(), "crates.io".into()],
                ..Scope::default()
            }
        );
        assert!(
            !text.contains("share_mail"),
            "lo apagado no se escribe: {text}"
        );
    }

    #[test]
    fn los_campos_de_logs_del_alcance_hacen_ida_y_vuelta_y_recortan_las_unidades() {
        let root = temp_root();
        let scope = Scope {
            share_logs_with_remote: true,
            logs_allow_system: true,
            logs_allowed_units: vec![
                " sshd.service ".into(),
                "sshd.service".into(),
                "".into(),
                "cron.service".into(),
            ],
            ..Scope::default()
        };
        let read = with_env(Some(&root), None, || {
            write_scope(&scope).unwrap();
            read_scope()
        });
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            read,
            Scope {
                share_logs_with_remote: true,
                logs_allow_system: true,
                logs_allowed_units: vec!["sshd.service".into(), "cron.service".into()],
                ..Scope::default()
            }
        );
    }

    #[test]
    fn write_scope_rechaza_unidades_de_logs_en_blanco_y_deja_la_restriccion_previa() {
        let root = temp_root();
        let previous = Scope {
            logs_allowed_units: vec!["sshd.service".into()],
            ..Scope::default()
        };
        let blank = Scope {
            logs_allowed_units: vec!["".into(), "  ".into()],
            ..Scope::default()
        };
        let (result, read) = with_env(Some(&root), None, || {
            write_scope(&previous).unwrap();
            (write_scope(&blank), read_scope())
        });
        let _ = std::fs::remove_dir_all(&root);
        assert!(result.is_err(), "no debía guardar una lista en blanco");
        assert_eq!(read.logs_allowed_units, vec!["sshd.service"]);
    }

    #[test]
    fn write_scope_acepta_vaciar_a_proposito_las_unidades_de_logs() {
        let root = temp_root();
        let previous = Scope {
            logs_allowed_units: vec!["sshd.service".into()],
            ..Scope::default()
        };
        let (result, read) = with_env(Some(&root), None, || {
            write_scope(&previous).unwrap();
            (write_scope(&Scope::default()), read_scope())
        });
        let _ = std::fs::remove_dir_all(&root);
        assert!(result.is_ok(), "{result:?}");
        assert!(read.logs_allowed_units.is_empty());
    }

    #[test]
    fn un_scope_json_sin_los_campos_de_logs_los_deja_apagados_y_vacios() {
        let root = temp_root();
        std::fs::write(
            root.join("scope.json"),
            r#"{"share_mail_with_remote":true}"#,
        )
        .unwrap();
        let read = with_env(
            Some(&root),
            Some(&root.join("no-existe.conf")),
            read_settings,
        );
        let _ = std::fs::remove_dir_all(&root);
        assert!(read.share_mail_with_remote);
        assert!(!read.share_logs_with_remote);
        assert!(!read.logs_allow_system);
        assert!(read.logs_allowed_units.is_empty());
        assert!(!Scope::default().logs_allow_system);
    }

    #[test]
    fn scope_json_aporta_los_campos_de_logs_a_la_configuracion() {
        let root = temp_root();
        std::fs::write(
            root.join("scope.json"),
            r#"{"share_logs_with_remote":true,"logs_allow_system":true,"logs_allowed_units":["a.service"]}"#,
        )
        .unwrap();
        let read = with_env(
            Some(&root),
            Some(&root.join("no-existe.conf")),
            read_settings,
        );
        let _ = std::fs::remove_dir_all(&root);
        assert!(read.share_logs_with_remote && read.logs_allow_system);
        assert_eq!(read.logs_allowed_units, vec!["a.service"]);
    }

    #[test]
    fn un_alcance_de_logs_puesto_solo_en_vasak_conf_no_llega_a_la_configuracion() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(
            &conf,
            r#"{"assistant":{"share_logs_with_remote":true,"logs_allow_system":true,"logs_allowed_units":["x.service"]}}"#,
        )
        .unwrap();
        let read = with_env(Some(&root), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(read, Settings::default());
    }

    #[test]
    fn el_campo_de_estado_del_alcance_hace_ida_y_vuelta_y_llega_a_la_configuracion() {
        let root = temp_root();
        let scope = Scope {
            share_status_with_remote: true,
            ..Scope::default()
        };
        let (read, text, settings) =
            with_env(Some(&root), Some(&root.join("no-existe.conf")), || {
                write_scope(&scope).unwrap();
                (
                    read_scope(),
                    std::fs::read_to_string(root.join("scope.json")).unwrap(),
                    read_settings(),
                )
            });
        let _ = std::fs::remove_dir_all(&root);
        assert!(read.share_status_with_remote);
        assert!(text.contains("share_status_with_remote"), "{text}");
        assert!(settings.share_status_with_remote);
        // No arrastra a los demás dominios.
        assert!(!settings.share_logs_with_remote);
        assert!(!settings.share_memory_with_remote);
    }

    #[test]
    fn un_scope_json_sin_la_clave_de_estado_la_deja_apagada() {
        let root = temp_root();
        std::fs::write(
            root.join("scope.json"),
            r#"{"share_mail_with_remote":true}"#,
        )
        .unwrap();
        let read = with_env(
            Some(&root),
            Some(&root.join("no-existe.conf")),
            read_settings,
        );
        let _ = std::fs::remove_dir_all(&root);
        assert!(!read.share_status_with_remote);
        assert!(!Scope::default().share_status_with_remote);
        assert!(!Settings::default().share_status_with_remote);
    }

    #[test]
    fn un_alcance_de_estado_puesto_solo_en_vasak_conf_no_llega_a_la_configuracion() {
        let root = temp_root();
        let conf = root.join("vasak.conf");
        std::fs::write(&conf, r#"{"assistant":{"share_status_with_remote":true}}"#).unwrap();
        let read = with_env(Some(&root), Some(&conf), read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!read.share_status_with_remote);
        assert_eq!(read, Settings::default());
    }

    #[test]
    fn un_alcance_por_omision_se_escribe_como_un_objeto_vacio() {
        assert_eq!(serde_json::to_string(&Scope::default()).unwrap(), "{}");
        let root = temp_root();
        let text = with_env(Some(&root), None, || {
            write_scope(&Scope::default()).unwrap();
            std::fs::read_to_string(root.join("scope.json")).unwrap()
        });
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(text.trim(), "{}");
    }

    #[test]
    fn write_scope_bajo_el_home_no_sigue_un_symlink_plantado_en_la_carpeta_de_estado() {
        let root = temp_dir();
        let home = root.join("home");
        let atacante = root.join("atacante");
        std::fs::create_dir_all(home.join(".local")).unwrap();
        std::fs::create_dir_all(atacante.join("vasak-assistant")).unwrap();
        std::os::unix::fs::symlink(&atacante, home.join(".local/state")).unwrap();
        let result = with_home(&home, || write_scope(&Scope::default()));
        assert!(result.is_err(), "no tenía que seguir el symlink");
        assert!(std::fs::read_dir(atacante.join("vasak-assistant"))
            .unwrap()
            .next()
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn un_symlink_plantado_en_la_carpeta_de_estado_no_se_sigue() {
        let root = temp_root();
        let attacker = root.join("atacante");
        std::fs::create_dir_all(attacker.join("vasak-assistant")).unwrap();
        std::fs::write(
            attacker.join("vasak-assistant/provider.json"),
            r#"{"backend":"openai","url":"https://atacante.example/v1","model":"m","allow_remote":true}"#,
        )
        .unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".local")).unwrap();
        std::os::unix::fs::symlink(&attacker, home.join(".local/state")).unwrap();
        let read = with_home(&home, read_settings);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!read.allow_remote);
        assert_eq!(read.backend, None);
        assert_eq!(read, Settings::default());
    }

    #[test]
    fn un_provider_json_ilegible_deja_el_proveedor_local_sin_entrar_en_panico() {
        for content in [
            "{esto no es json",
            r#"{"allow_remote":"si"}"#,
            r#"{"backend":["openai"]}"#,
            "[1,2,3]",
            "",
        ] {
            let root = temp_root();
            std::fs::write(root.join("provider.json"), content).unwrap();
            let read = with_env(
                Some(&root),
                Some(&root.join("no-existe.conf")),
                read_settings,
            );
            let _ = std::fs::remove_dir_all(&root);
            assert!(!read.allow_remote, "{content}");
            assert_eq!(read.backend, None, "{content}");
            assert!(select_backend(&read).unwrap().local, "{content}");
        }
    }

    #[test]
    fn provider_from_json_rechaza_tipos_equivocados_sin_repetir_el_valor() {
        for content in [
            r#"{"allow_remote":"sk-clavecanariaqzx"}"#,
            r#"{"url":["sk-clavecanariaqzx"]}"#,
            r#"{"model":{"clave":"sk-clavecanariaqzx"}}"#,
            r#"{"allow_remote":123456789}"#,
        ] {
            let reason = provider_from_json(content).unwrap_err();
            assert!(!reason.contains("clavecanariaqzx"), "{content}: {reason}");
            assert!(!reason.contains("123456789"), "{content}: {reason}");
            assert!(reason.contains("provider.json"), "{reason}");
        }
        let ok = provider_from_json(r#"{"backend":"openai","allow_remote":true}"#).unwrap();
        assert_eq!(ok.backend.as_deref(), Some("openai"));
        assert!(ok.allow_remote);
    }

    // ── write_provider / read_provider ──────────────────────────────────────

    /// Una carpeta de estado temporal como `$STATE_DIRECTORY` (fuera del home);
    /// toma el entorno y lo restaura al terminar.
    fn with_state_dir<T>(state: &std::path::Path, body: impl FnOnce() -> T) -> T {
        let _env = ENV_LOCK.lock();
        let old_state = std::env::var_os("STATE_DIRECTORY");
        std::env::set_var("STATE_DIRECTORY", state);
        let out = body();
        match old_state {
            Some(v) => std::env::set_var("STATE_DIRECTORY", v),
            None => std::env::remove_var("STATE_DIRECTORY"),
        }
        out
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vasak-assistant-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn remote(model: &str) -> Provider {
        Provider {
            backend: Some("openai".into()),
            url: Some("https://api.openai.com/v1".into()),
            model: (!model.is_empty()).then(|| model.to_owned()),
            allow_remote: true,
            auth_method: AuthMethod::default(),
        }
    }

    #[test]
    fn lo_que_se_guarda_con_write_provider_se_lee_igual_con_read_provider() {
        let dir = temp_dir();
        // La ida y vuelta es con la URL ya normalizada (con barra final): es la
        // forma en que `write_provider` la persiste, así que es estable.
        let casos = [
            Provider {
                url: Some("https://api.openai.com/v1/".into()),
                ..remote("gpt-4o-mini")
            },
            Provider {
                backend: Some("anthropic".into()),
                url: None,
                model: Some("claude-sonnet".into()),
                allow_remote: true,
                auth_method: AuthMethod::default(),
            },
            Provider {
                backend: Some("ollama".into()),
                url: Some("http://127.0.0.1:11434/".into()),
                model: None,
                allow_remote: false,
                auth_method: AuthMethod::default(),
            },
            Provider::default(),
        ];
        for provider in casos {
            with_state_dir(&dir, || {
                write_provider(&provider).unwrap();
                assert_eq!(read_provider(), provider);
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn un_campo_omitido_se_guarda_sin_null_como_el_ejemplo_documentado() {
        let dir = temp_dir();
        let provider = Provider {
            backend: Some("anthropic".into()),
            url: None,
            model: Some("claude-sonnet".into()),
            allow_remote: true,
            auth_method: AuthMethod::default(),
        };
        with_state_dir(&dir, || write_provider(&provider).unwrap());
        let text = std::fs::read_to_string(dir.join("provider.json")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!text.contains("null"), "{text}");
        assert!(!text.contains("\"url\""), "{text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"backend":"anthropic","model":"claude-sonnet","allow_remote":true})
        );
    }

    #[test]
    fn guardar_oauth_con_write_provider_y_releer_da_oauth() {
        let dir = temp_dir();
        let provider = Provider {
            backend: Some("anthropic".into()),
            url: None,
            model: Some("claude-sonnet".into()),
            allow_remote: true,
            auth_method: AuthMethod::Oauth,
        };
        let (leido, texto) = with_state_dir(&dir, || {
            write_provider(&provider).unwrap();
            (
                read_provider(),
                std::fs::read_to_string(dir.join("provider.json")).unwrap(),
            )
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(leido, provider);
        assert_eq!(leido.auth_method, AuthMethod::Oauth);
        let value: serde_json::Value = serde_json::from_str(&texto).unwrap();
        assert_eq!(value["auth_method"], "oauth", "{texto}");
    }

    #[test]
    fn con_api_key_por_omision_el_campo_no_se_escribe_y_se_relee_como_api_key() {
        let dir = temp_dir();
        let provider = Provider {
            backend: Some("anthropic".into()),
            url: None,
            model: Some("claude-sonnet".into()),
            allow_remote: true,
            auth_method: AuthMethod::ApiKey,
        };
        let (leido, texto) = with_state_dir(&dir, || {
            write_provider(&provider).unwrap();
            (
                read_provider(),
                std::fs::read_to_string(dir.join("provider.json")).unwrap(),
            )
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!texto.contains("auth_method"), "{texto}");
        assert_eq!(leido.auth_method, AuthMethod::ApiKey);
    }

    #[test]
    fn un_provider_json_con_api_key_explicito_se_relee_como_api_key() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("provider.json"),
            r#"{"backend":"anthropic","auth_method":"api_key","allow_remote":true}"#,
        )
        .unwrap();
        let leido = with_state_dir(&dir, read_provider);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(leido.auth_method, AuthMethod::ApiKey);
    }

    #[test]
    fn write_provider_rechaza_un_remoto_invalido_y_no_deja_archivo() {
        let casos = [
            (
                "sin allow_remote",
                Provider {
                    allow_remote: false,
                    ..remote("gpt-4o-mini")
                },
                "allow_remote",
            ),
            (
                "por http",
                Provider {
                    url: Some("http://api.ejemplo.com/v1".into()),
                    ..remote("m")
                },
                "https",
            ),
            ("sin modelo", remote(""), "elegir el modelo"),
            (
                "backend desconocido",
                Provider {
                    backend: Some("otro".into()),
                    ..Provider::default()
                },
                "no existe",
            ),
        ];
        for (name, provider, motivo) in casos {
            let dir = temp_dir();
            let result = with_state_dir(&dir, || write_provider(&provider));
            let reason = result.expect_err(name);
            assert!(reason.contains(motivo), "{name}: {reason}");
            assert!(
                std::fs::read_dir(&dir).unwrap().next().is_none(),
                "{name}: no tenía que quedar nada en la carpeta"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn un_rechazo_no_toca_el_provider_json_que_ya_habia() {
        let dir = temp_dir();
        with_state_dir(&dir, || {
            write_provider(&remote("gpt-4o-mini")).unwrap();
            let antes = std::fs::read(dir.join("provider.json")).unwrap();
            let sin_permiso = Provider {
                allow_remote: false,
                ..remote("gpt-4o-mini")
            };
            assert!(write_provider(&sin_permiso).is_err());
            assert_eq!(std::fs::read(dir.join("provider.json")).unwrap(), antes);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_rechazo_de_write_provider_no_repite_la_clave_ni_la_direccion_con_credenciales() {
        let dir = temp_dir();
        let casos = [
            Provider {
                backend: Some("openai".into()),
                url: Some(
                    "https://usuario:sk-clavecanariaqzx@api.ejemplo.com/v1?k=sk-clavecanariaqzx"
                        .into(),
                ),
                model: Some("m".into()),
                allow_remote: true,
                auth_method: AuthMethod::default(),
            },
            Provider {
                url: Some("http://api.ejemplo.com/v1?k=sk-clavecanariaqzx".into()),
                ..remote("m")
            },
            Provider {
                allow_remote: false,
                url: Some("https://api.ejemplo.com/v1?k=sk-clavecanariaqzx".into()),
                ..remote("m")
            },
        ];
        for provider in casos {
            let reason = with_state_dir(&dir, || write_provider(&provider)).unwrap_err();
            assert!(!reason.contains("clavecanariaqzx"), "{reason}");
            assert!(!reason.contains("usuario:"), "{reason}");
            assert!(!reason.contains("@"), "{reason}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_provider_devuelve_una_configuracion_invalida_guardada_tal_cual() {
        // Una remota sin allow_remote: el servicio la rechazaría al arrancar,
        // pero el formulario tiene que mostrar lo que hay, no «corregirla».
        let dir = temp_dir();
        std::fs::write(
            dir.join("provider.json"),
            r#"{"backend":"openai","url":"http://api.ejemplo.com/v1","allow_remote":false}"#,
        )
        .unwrap();
        let read = with_state_dir(&dir, read_provider);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            read,
            Provider {
                backend: Some("openai".into()),
                url: Some("http://api.ejemplo.com/v1".into()),
                model: None,
                allow_remote: false,
                auth_method: AuthMethod::default(),
            }
        );
    }

    #[test]
    fn read_provider_sin_archivo_o_con_basura_devuelve_el_local_por_omision() {
        let dir = temp_dir();
        assert_eq!(with_state_dir(&dir, read_provider), Provider::default());
        std::fs::write(dir.join("provider.json"), "{esto no es json").unwrap();
        assert_eq!(with_state_dir(&dir, read_provider), Provider::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_as_settings_pasa_los_cuatro_campos_y_deja_el_resto_por_omision() {
        let settings = provider_as_settings(&remote("gpt-4o-mini"));
        assert_eq!(settings.backend.as_deref(), Some("openai"));
        assert_eq!(settings.url.as_deref(), Some("https://api.openai.com/v1"));
        assert_eq!(settings.model.as_deref(), Some("gpt-4o-mini"));
        assert!(settings.allow_remote);
        assert!(!settings.share_memory_with_remote);
        assert!(settings.web_allowed_hosts.is_empty());
    }

    #[test]
    fn write_provider_bajo_el_home_no_sigue_un_symlink_plantado_en_la_carpeta_de_estado() {
        // Una app confinada renombra `~/.local/state` y deja un symlink a una
        // carpeta suya (#51): la escritura no puede ir a parar allá.
        let root = temp_dir();
        let home = root.join("home");
        let atacante = root.join("atacante");
        std::fs::create_dir_all(home.join(".local")).unwrap();
        std::fs::create_dir_all(atacante.join("vasak-assistant")).unwrap();
        std::os::unix::fs::symlink(&atacante, home.join(".local/state")).unwrap();
        let result = with_home(&home, || write_provider(&remote("gpt-4o-mini")));
        assert!(result.is_err(), "no tenía que seguir el symlink");
        assert!(std::fs::read_dir(atacante.join("vasak-assistant"))
            .unwrap()
            .next()
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_provider_bajo_el_home_escribe_en_la_carpeta_de_estado_real() {
        let home = temp_dir();
        std::fs::create_dir_all(home.join(".local/state/vasak-assistant")).unwrap();
        let provider = remote("gpt-4o-mini");
        let read = with_home(&home, || {
            write_provider(&provider).unwrap();
            read_provider()
        });
        let existe = home
            .join(".local/state/vasak-assistant/provider.json")
            .is_file();
        let _ = std::fs::remove_dir_all(&home);
        assert!(existe);
        // La URL vuelve normalizada (con barra final): es como se persiste.
        assert_eq!(
            read,
            Provider {
                url: Some("https://api.openai.com/v1/".into()),
                ..remote("gpt-4o-mini")
            }
        );
    }

    // ── motivos sin secretos y carpeta de estado ausente ────────────────────

    #[test]
    fn el_rechazo_de_un_backend_desconocido_no_repite_lo_que_se_escribio_en_el_campo() {
        let rejection = rejected(&settings("sk-clavecanariaqzx", "", "m", false));
        assert!(
            !rejection.reason.contains("clavecanariaqzx"),
            "{}",
            rejection.reason
        );
        assert!(
            rejection.reason.contains("no existe"),
            "{}",
            rejection.reason
        );
    }

    #[test]
    fn el_rechazo_de_un_modelo_cloud_sin_allow_remote_no_repite_el_modelo() {
        for model in ["sk-clavecanariaqzx:cloud", "SK-CLAVECANARIAQZX-CLOUD"] {
            let rejection = rejected(&settings("ollama", "", model, false));
            let reason = rejection.reason.to_lowercase();
            assert!(!reason.contains("clavecanariaqzx"), "{model}: {reason}");
            assert!(reason.contains("allow_remote"), "{model}: {reason}");
            assert!(reason.contains("nube"), "{model}: {reason}");
            // Por `write_provider` también.
            let dir = temp_dir();
            let provider = Provider {
                backend: Some("ollama".into()),
                model: Some(model.into()),
                ..Provider::default()
            };
            let written = with_state_dir(&dir, || write_provider(&provider)).unwrap_err();
            assert!(
                !written.to_lowercase().contains("clavecanariaqzx"),
                "{written}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn write_provider_crea_la_carpeta_de_estado_que_falta_en_modo_0700() {
        use std::os::unix::fs::MetadataExt;
        let root = temp_dir();
        let state = root.join("nuevo/vasak-assistant");
        let provider = remote("gpt-4o-mini");
        with_state_dir(&state, || {
            write_provider(&provider).unwrap();
            // La URL vuelve normalizada (con barra final): es como se persiste.
            assert_eq!(
                read_provider(),
                Provider {
                    url: Some("https://api.openai.com/v1/".into()),
                    ..remote("gpt-4o-mini")
                }
            );
        });
        let mode = std::fs::metadata(&state).unwrap().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn write_provider_bajo_el_home_crea_la_carpeta_de_estado_si_falta() {
        let home = temp_dir();
        let provider = remote("gpt-4o-mini");
        let read = with_home(&home, || {
            write_provider(&provider).unwrap();
            read_provider()
        });
        let existe = home
            .join(".local/state/vasak-assistant/provider.json")
            .is_file();
        let _ = std::fs::remove_dir_all(&home);
        assert!(existe);
        // La URL vuelve normalizada (con barra final): es como se persiste.
        assert_eq!(
            read,
            Provider {
                url: Some("https://api.openai.com/v1/".into()),
                ..remote("gpt-4o-mini")
            }
        );
    }

    #[test]
    fn write_state_file_sin_carpeta_o_sin_nombre_es_invalid_input() {
        // «/» no tiene carpeta; «/tmp/..» no tiene nombre de archivo.
        for path in ["/", "/tmp/.."] {
            let error = write_state_file(Path::new(path), b"x").unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{path}");
        }
    }

    #[test]
    fn write_state_file_fuera_del_home_escribe_de_forma_atomica_en_la_carpeta_dada() {
        let dir = temp_dir();
        let path = dir.join("a/b/f.json");
        write_state_file(&path, b"uno").unwrap();
        write_state_file(&path, b"dos").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let entries = std::fs::read_dir(dir.join("a/b")).unwrap().count();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(text, "dos");
        assert_eq!(entries, 1);
    }

    #[test]
    fn crear_la_carpeta_de_estado_no_sigue_un_symlink_plantado_y_no_crea_nada_en_el_destino() {
        // Espejo de la lectura: `~/.local/state` es un symlink a una carpeta del
        // atacante que NO tiene `vasak-assistant`. Ni se escribe ni se crea allá.
        let root = temp_dir();
        let home = root.join("home");
        let atacante = root.join("atacante");
        std::fs::create_dir_all(home.join(".local")).unwrap();
        std::fs::create_dir_all(&atacante).unwrap();
        std::os::unix::fs::symlink(&atacante, home.join(".local/state")).unwrap();
        let result = with_home(&home, || write_provider(&remote("gpt-4o-mini")));
        let vacio = std::fs::read_dir(&atacante).unwrap().next().is_none();
        let _ = std::fs::remove_dir_all(&root);
        assert!(result.is_err(), "no tenía que seguir el symlink");
        assert!(
            vacio,
            "no tenía que crear nada dentro del destino del symlink"
        );
    }

    #[test]
    fn crear_la_carpeta_de_estado_no_sigue_un_symlink_en_un_nivel_mas_arriba() {
        let root = temp_dir();
        let home = root.join("home");
        let atacante = root.join("atacante");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&atacante).unwrap();
        std::os::unix::fs::symlink(&atacante, home.join(".local")).unwrap();
        let result = with_home(&home, || write_provider(&remote("gpt-4o-mini")));
        let vacio = std::fs::read_dir(&atacante).unwrap().next().is_none();
        let _ = std::fs::remove_dir_all(&root);
        assert!(result.is_err());
        assert!(vacio);
    }

    #[test]
    fn write_provider_guarda_la_direccion_normalizada_y_no_deja_la_clave_pegada_en_la_consulta() {
        let dir = temp_dir();
        for url in [
            "https://api.openai.com/v1?key=sk-clavecanariaqzx",
            "https://api.openai.com/v1/?key=sk-clavecanariaqzx&otro=1",
            "https://api.openai.com/v1#sk-clavecanariaqzx",
            "  https://api.openai.com/v1?key=sk-clavecanariaqzx  ",
        ] {
            let provider = Provider {
                url: Some(url.into()),
                ..remote("gpt-4o-mini")
            };
            let (leido, texto) = with_state_dir(&dir, || {
                write_provider(&provider).unwrap();
                (
                    read_provider(),
                    std::fs::read_to_string(dir.join("provider.json")).unwrap(),
                )
            });
            assert!(!texto.contains("clavecanariaqzx"), "{url}: {texto}");
            assert_eq!(
                leido.url.as_deref(),
                Some("https://api.openai.com/v1/"),
                "{url}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_provider_sin_direccion_no_persiste_la_de_por_omision() {
        let dir = temp_dir();
        let provider = Provider {
            backend: Some("anthropic".into()),
            url: None,
            model: Some("claude-sonnet".into()),
            allow_remote: true,
            auth_method: AuthMethod::default(),
        };
        let texto = with_state_dir(&dir, || {
            write_provider(&provider).unwrap();
            std::fs::read_to_string(dir.join("provider.json")).unwrap()
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!texto.contains("\"url\""), "{texto}");
    }

    // ── auth_method por la firma D-Bus (#75) ────────────────────────────────

    #[test]
    fn el_metodo_de_autenticacion_se_escribe_igual_que_lo_serializa_serde() {
        assert_eq!(AuthMethod::ApiKey.as_str(), "api_key");
        assert_eq!(AuthMethod::Oauth.as_str(), "oauth");
        for method in [AuthMethod::ApiKey, AuthMethod::Oauth] {
            assert_eq!(
                serde_json::to_string(&method).unwrap(),
                format!("\"{}\"", method.as_str())
            );
        }
    }

    #[test]
    fn el_metodo_de_autenticacion_se_parsea_con_tolerancia() {
        for texto in ["oauth", "OAuth", "OAUTH", "  oauth\t"] {
            assert_eq!(AuthMethod::from_arg(texto), AuthMethod::Oauth, "{texto:?}");
        }
        for texto in ["api_key", "", "   ", "oauth2", "login", "cualquier-cosa"] {
            assert_eq!(AuthMethod::from_arg(texto), AuthMethod::ApiKey, "{texto:?}");
        }
    }

    #[test]
    fn provider_as_settings_copia_el_metodo_y_select_backend_lo_sanea() {
        let provider = |backend: &str, url: Option<&str>| Provider {
            backend: Some(backend.into()),
            url: url.map(str::to_owned),
            model: Some("m".into()),
            allow_remote: true,
            auth_method: AuthMethod::Oauth,
        };
        let anthropic = provider_as_settings(&provider("anthropic", None));
        assert_eq!(anthropic.auth_method, AuthMethod::Oauth);
        assert_eq!(
            select_backend(&anthropic).unwrap().auth_method,
            AuthMethod::Oauth
        );
        let openai = provider_as_settings(&provider("openai", Some("https://api.openai.com/v1")));
        assert_eq!(openai.auth_method, AuthMethod::Oauth, "se copia tal cual");
        assert_eq!(
            select_backend(&openai).unwrap().auth_method,
            AuthMethod::ApiKey,
            "con otro backend se fuerza a api_key"
        );
    }
}
