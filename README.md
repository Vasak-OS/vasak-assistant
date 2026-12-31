# vasak-assistant

El asistente de IA residente de VasakOS — **Lince**. Un servicio local que
responde desde la máquina, con el modelo que elija cada persona —desde uno
totalmente local hasta el proveedor que prefiera— y **sin tocar ningún dato sin
permiso**: cada dominio que Lince puede leer —correo, calendario, contactos,
archivos, la web— es un permiso que se concede, igual que los tokens de
`vasak-accounts`.

El diseño completo, las fases y el porqué viven en el issue ancla **#1**.

## Lo que hay hoy (fases 1 a 4)

El servicio y el contrato:

- **`protocol/`** (`vasak-assistant-protocol`): el contrato D-Bus
  (`ar.net.vasak.os.Assistant` en `/ar/net/vasak/os/Assistant`), los tipos que
  viajan, los límites y el proxy de zbus 5.
- **`daemon/`** (`vasak-assistant-daemon`, binario `vasak-assistant`): conversa
  con un modelo por uno de tres backends intercambiables:
  - **`ollama`** (por omisión): [Ollama](https://ollama.com) en
    `http://127.0.0.1:11434`.
  - **`openai`**: cualquier servidor compatible con la API de OpenAI —el propio
    OpenAI y la mayoría de los proveedores, o llama.cpp server y LM Studio en la
    máquina—.
  - **`anthropic`**: la Messages API nativa de Claude, en
    `https://api.anthropic.com/v1`. Es remoto: pide `allow_remote`, `https` y el
    modelo (por ejemplo `claude-sonnet-5-5`). Se autentica de dos maneras, según
    `auth_method` en `provider.json` (ver abajo): con una **clave de API** guardada
    en el llavero (`api_key`, por omisión), o con el **login web** de Anthropic
    (`oauth`): se inicia sesión una vez con `ant auth login` y el token lo obtiene y
    refresca el broker corriendo `ant`; así no hay ninguna clave que guardar ni que
    renovar a mano. El login web es sólo para Anthropic; los demás backends usan
    siempre clave.

    > El login web necesita la CLI de Anthropic (`ant`) instalada en
    > **`/usr/bin/ant`** —la que trae el paquete del sistema—. El broker la ejecuta
    > por esa ruta absoluta (por seguridad: no busca en el `PATH`), así que una
    > instalación en otra ruta (`GOPATH/bin`, `~/go/bin`, `~/.local/bin`…) **no la
    > usa**: con `auth_method: oauth` y sin `ant` en `/usr/bin/ant`, Anthropic queda
    > no disponible con el motivo. El `api_key` no necesita `ant`.

  Las conversaciones viven en memoria y se pierden al cerrar el servicio.

Los dominios sobre los que puede tener una capacidad son `mail`, `calendar`,
`contacts`, `files`, `web`, `help`, `memory`, `status`, `diagnostics` y `logs`;
`Capabilities` informa cada uno como disponible o no, con el motivo. Entre ellos, la habilidad de **logs**
(dominio `logs`, permiso `logs`) ofrece la herramienta `read_logs`, que lee el
registro del sistema (journald) corriendo `journalctl` como proceso hijo —hora,
prioridad, unidad y mensaje— sólo de lectura: por omisión el journal de la sesión
de la persona, y el del sistema (`scope=system`) si se habilitó
(`logs_allow_system`). La habilidad de **estado del sistema** (dominio `status`,
permiso `status`) ofrece la herramienta `read_system_status`, que lee directo de
`/proc` y `/sys` —sin servicio ni red— el uso de CPU y de memoria, la carga, la
batería, las interfaces de red y los procesos que más consumen; el `%cpu` sale de
dos muestras separadas por una ventana corta (300 ms) y de cada proceso se expone
sólo la línea de comandos redactada y recortada, nunca `exe`, `environ`, `cwd`, el
uid ni la IP. La habilidad de **ayuda** (dominio `help`) ofrece la herramienta
`search_help`, que responde preguntas de «cómo hacer las cosas» en VasakOS buscando
en un corpus local de documentación y **citando la fuente** (ver «El corpus de
ayuda» más abajo); si la documentación no cubre la pregunta, lo dice en vez de
inventar. No toca datos de la persona ni sale a la red, así que —a diferencia de los
demás— no exige permiso ni queda tras un gate de compartir: se ofrece siempre,
también con un modelo remoto; el contenido igual viaja enmarcado como dato no
confiable. Su propia memoria (`memory`) figura disponible cuando está
encendida y abierta (ver más abajo). Si el backend no responde, no tiene el modelo,
pide una clave que no está o la configuración no se puede usar, `Status` lo dice
con un motivo legible y `Chat` devuelve el error
`ar.net.vasak.os.Assistant.Error.Unavailable`; el servicio sigue en pie.

## Los atajos instantáneos

Algunos pedidos son comandos deterministas —«abrí el menú», «abrí el lanzador»—
que no hace falta pasarle al modelo. `ChatTurn` los resuelve por coincidencia de
patrón **antes** de consultar al modelo y los ejecuta por D-Bus del escritorio:
más rápido, gratis y **privado**, porque el texto de la persona no viaja al
modelo ni al broker. Un pedido que no coincide con ningún atajo cae al flujo
normal con el modelo. Sólo corren para un llamador **no confinado** (como las
habilidades); un `Chat` sin acciones no los usa.

El catálogo es **cerrado y fijo en el binario**: cada atajo invoca un método de
`org.vasak.os.Desktop` (el servicio de sesión de `vasak-desktop`). Antes de
invocarlo se verifica que el dueño del nombre sea el escritorio real —su proceso
corre en el cgroup de `vasak-desktop.service`—, con la misma defensa en capas que
la verificación del dueño del nombre del propio asistente (issues #5/#46); falla
cerrado. Los atajos reversibles y sin datos de la persona se ejecutan directo;
uno irreversible o sobre datos de la persona **no**: pasa por la confirmación en
código (`Pending`/`ConfirmAction`), la misma que una acción de las habilidades.

| Se dice (ejemplos) | Hace | Método | |
|---|---|---|---|
| «abrí el menú» | abre el menú de aplicaciones | `OpenMenu` | directo |
| «abrí el centro de control» | abre el centro de control | `OpenControlCenter` | directo |
| «abrí el portapapeles» | abre el historial del portapapeles | `OpenClipboard` | directo |
| «abrí el lanzador» | abre el lanzador/búsqueda | `OpenSearch` | directo |
| «cambiar el fondo» | abre el selector de fondos | `OpenWallpaperPicker` | directo |
| «menú de sesión» | abre el menú de sesión | `OpenSessionPopup` | directo |
| «pausá el fondo» | pausa el fondo animado | `PauseWallpaper` | directo |
| «reanudá el fondo» | reanuda el fondo animado | `ResumeWallpaper` | directo |
| «borrá mi tiempo de pantalla» | borra el historial de tiempo de pantalla | `ClearScreenTime` | **confirma** |

**Qué queda afuera, a propósito.** Lanzar una aplicación, el volumen, el brillo y
«nueva nota» —los ejemplos del issue— **no** tienen hoy un método D-Bus de sesión
propio de VasakOS: el volumen va por `pactl`, el brillo por `logind` en el bus de
sistema, y lanzar o abrir una nota son comandos internos de cada aplicación. No se
inventa un endpoint; esos atajos quedan fuera hasta que exista el servicio. Por lo
mismo, no se usa `PresentApp` (sólo trae al frente una ventana ya abierta: mentiría
cuando la app está cerrada).

**El idioma y cómo se extiende.** Las frases de fábrica están en español (voseo
rioplatense y formas neutras). Se pueden **sumar** frases —otros idiomas incluidos—
en `~/.local/state/vasak-assistant/shortcuts.json`, un objeto `{"clave de acción":
["frase", …]}` con las claves `open_menu`, `open_control_center`, `open_clipboard`,
`open_launcher`, `open_wallpaper_picker`, `open_session_menu`, `pause_wallpaper`,
`resume_wallpaper` y `clear_screen_time`. El archivo sólo **agrega frases** a las
acciones del catálogo; no puede inventar acciones nuevas. Una clave desconocida se
ignora; si el archivo falta o no parsea, se usan sólo las frases de fábrica. La
carpeta de estado es la misma que la del proveedor y la memoria, no `vasak.conf`
(#67).

## Configuración

La configuración se lee de **dos** archivos al arrancar. Los dos los leen **los
dos** servicios (el demonio y el broker), así que después de cambiar cualquiera
hay que reiniciar ambos:
`systemctl --user restart vasak-assistant vasak-assistant-broker`. Reiniciar uno
solo deja al broker con la config vieja; para que la conversación no salga hacia
el proveedor anterior, rechaza los pedidos hasta que las dos coincidan. El chequeo
es por **proveedor** y no lo cubre todo: cambiar sólo la URL de un mismo proveedor
(y reiniciar un proceso solo) no se rechaza —el broker retiene la clave nueva pero
puede postear el cuerpo a la URL vieja—, y un demonio viejo que no manda el
proveedor se saltea el chequeo. Por eso, reiniciá siempre los dos con la versión
nueva.

### El proveedor: `~/.local/state/vasak-assistant/provider.json`

El **proveedor remoto** —`backend`, `url`, `model`, `allow_remote`: qué modelo,
en qué dirección, y si la conversación puede salir de la máquina— vive en
`provider.json`, dentro de la carpeta de estado que systemd crea con
`StateDirectory=` (modo `0700`). Es un objeto JSON plano. Todo es opcional; sin el
archivo, Ollama local. Lo escribe el panel de Configuración por D-Bus
(`SetProvider`, con `GetProvider` para leerlo): ya no se edita a mano.

**No** va en `vasak.conf`: ese archivo lo puede escribir cualquier aplicación con
acceso al home (una AppImage), y poniendo `allow_remote: true` y su propia URL
mandaría las conversaciones a su servidor (vasak-assistant#51). La carpeta de
estado, en cambio, el perfil AppArmor `vasak-appimage` la niega a las apps
confinadas, y el servicio la lee sin seguir symlinks. Si tenías el proveedor en la
sección `assistant` de `vasak.conf` (0.3.x), movelo acá: lo de `vasak.conf` se
ignora (el servicio lo avisa en el registro).

```json
{
  "backend": "openai",
  "url": "https://api.openai.com/v1",
  "model": "gpt-4o-mini",
  "allow_remote": true
}
```

| Clave | Por omisión |
|---|---|
| `backend` | `ollama`; también `openai` o `anthropic` |
| `url` | `http://127.0.0.1:11434` con `ollama`, `http://127.0.0.1:8080/v1` (llama.cpp server) con `openai`, `https://api.anthropic.com/v1` con `anthropic` |
| `model` | el primero que ofrezca el backend; con un remoto es obligatorio |
| `allow_remote` | `false` |
| `auth_method` | `api_key` (clave en el llavero); con Anthropic también `oauth` (login web vía `ant auth login`, el token lo maneja el broker). En otros backends se ignora: siempre clave |

### El alcance fino: `~/.local/state/vasak-assistant/scope.json`

Las decisiones finas —qué datos se comparten con un remoto y el alcance de las
habilidades— viven en `scope.json`, dentro de la misma carpeta de estado que
`provider.json` (la que systemd crea con `StateDirectory=`, modo `0700`). Es un
objeto JSON plano; todo es opcional, y sin el archivo nada se comparte y Lince no
ve archivos ni sale a la web. Lo escribe el panel de Configuración por D-Bus
(`SetScope`, con `GetScope` para leerlo): no se edita a mano. Sin un remoto
configurado en `provider.json` los `share_*` no habilitan nada: no hay destino al
que compartir.

**No** va en `vasak.conf`: ese archivo lo puede escribir cualquier aplicación con
acceso al home (una AppImage), y poniendo `web_allowed_hosts` o `lince_files_roots`
propios ensancharía a qué sitios y carpetas llegan las habilidades sin pasar por el
panel (vasak-assistant#67, H1). La carpeta de estado, en cambio, el perfil AppArmor
`vasak-appimage` la niega a las apps confinadas, y el servicio la lee sin seguir
symlinks. Si tenías el alcance en la sección `assistant` de `vasak.conf` (0.3.x),
reconfiguralo desde el panel: lo de `vasak.conf` se ignora (el servicio lo avisa en
el registro).

```json
{
  "share_memory_with_remote": true,
  "lince_files_roots": ["~/Documentos", "~/Proyectos"],
  "web_allowed_hosts": ["docs.rs", "wikipedia.org"]
}
```

| Clave | Por omisión |
|---|---|
| `share_memory_with_remote` | `false`: con un backend remoto, la memoria no se lee ni se escribe |
| `share_mail_with_remote`, `share_calendar_with_remote`, `share_contacts_with_remote`, `share_files_with_remote`, `share_logs_with_remote`, `share_status_with_remote` | `false` |
| `lince_files_roots` | ninguna carpeta: sin configurar, Lince no ve archivos |
| `web_allowed_hosts` | ningún host: sin configurar, Lince no sale a la web |
| `logs_allow_system` | `false`: la habilidad de logs sólo mira el journal del usuario; el de sistema (`scope=system`) pide habilitarlo (y que la cuenta esté en el grupo `systemd-journal`) |
| `logs_allowed_units` | ninguna: sin lista, se puede consultar cualquier unidad; con lista, sólo las que figuran (y la unidad pasa a ser obligatoria) |

**Local o remoto.** Lo decide la dirección, no una declaración: un host
`localhost` o una IP de loopback es **local**; cualquier otro es **remoto**. Un
remoto sólo se usa con `allow_remote: true`, sólo por `https` y con el modelo
elegido; si no, queda no disponible con el motivo. En `Status`,
`model.local` dice si la conversación sale de la máquina (también con el
modelo rechazado: un alias remoto sin `allow_remote` figura no local), y
`model.host` identifica el backend configurado, no necesariamente el host
donde corre el modelo.

Con Ollama, además, un modelo puede correr fuera de la máquina aunque se le
hable al Ollama local, y cuenta como **remoto**: si su fila de `/api/tags` trae
`remote_host` (los `:cloud` y los alias que `ollama create` deja apuntando a
uno, con un nombre cualquiera) o si el nombre termina en `:cloud` o `-cloud`,
figure o no en la lista. Se decide en cada pedido con esa lista: si Ollama no
la da, no se manda nada, y un modelo que no figura en ella sólo se usa si es
`:cloud`/`-cloud`, como remoto. Al arrancar, con la configuración sola, sólo
se ve el nombre.

**La clave del proveedor nunca va en la configuración.** Se lee de
`vasak-keyring` (el Secret Service de la sesión), del ítem con los atributos
`service=ar.net.vasak.os.Assistant`, `url=` la dirección base terminada en `/`,
`purpose=provider` y el esquema protegido `xdg:schema=ar.net.vasak.os.Assistant`.
Se guarda desde **Configuración → Asistente**: Configuración no toca el
llavero, le pasa la clave al servicio, que es quien crea el ítem.

El esquema protegido es la defensa: `vasak-keyring` deja leer, crear y
reemplazar esos ítems sólo a `/usr/bin/vasak-assistant` (vasak-keyring#55), y
el servicio busca con el mismo esquema, así que un ítem común plantado por otro
programa no se usa. Por eso `secret-tool` no puede guardar la clave: se guarda
desde Configuración. No hay migración: un ítem sin el esquema, aunque tenga los
mismos `service` y `url`, no se cuenta ni se usa. Es a propósito: adoptar un
ítem viejo dejaría usar una clave que plantó otro programa. Quien haya guardado
la clave con la 0.2.x (sin el esquema) la tiene que volver a guardar desde
Configuración después de actualizar.

Por la misma razón, el binario de desarrollo (`cargo run`, en
`target/debug/vasak-assistant`) no es `/usr/bin/vasak-assistant` y el llavero no
lo deja pasar: ahí `SetProviderKey` falla, no se lee la clave del proveedor y la
memoria no se puede encender (no hay llave). Para probar eso hace falta el
paquete instalado; no hay una excepción de desarrollo en el llavero.

**Aplicaciones confinadas.** La memoria y las claves son de la persona, no de
cada aplicación. Si quien llama está confinado por AppArmor (el bus informa su
`LinuxSecurityLabel` y no es `unconfined`), `SetProviderKey`, `HasProviderKey`,
`SetProvider`, `HasProviderSession`, `SetScope`, `GetScope`, `MemoryStatus`,
`SetMemoryEnabled` y `ClearMemory` contestan
`ar.net.vasak.os.Assistant.Error.AccessDenied` —`SetProvider` y `SetScope` porque
no pueden cambiar a dónde van las conversaciones ni ensanchar lo que las
habilidades comparten; `GetProvider`, de sólo lectura y sin secretos, sigue
abierto, igual que `Models`. `GetScope` es la excepción entre los de lectura: va
cerrado porque sus rutas y hosts revelan qué carpetas y qué sitios usa la persona—,
y su `Chat` va sin memoria: no
se le pasan notas ni se aprende de lo que dice. `MemoryStatus` está cerrado
porque lo que ocupa la memoria crece con el uso. `Capabilities` sigue abierto,
pero a un confinado le informa `memory` como no disponible con un motivo fijo
(«No disponible para aplicaciones confinadas»), sin abrir la base ni preguntar
al llavero. Sin AppArmor no hay etiqueta y se deja pasar; una etiqueta vacía
cuenta como confinada.

Cuenta como confinado todo lo que tenga perfil, aunque esté en modo complain
(por ejemplo `busctl` y `qdbus`) o sea un perfil `(unconfined)` con nombre
(Flatpak, Firefox): `Chat` va sin memoria y los métodos de control dan
`AccessDenied`. Sólo pasa la etiqueta `unconfined` a secas. Configuración, el
chat y la CLI propia del asistente no tienen perfil. Si Configuración
(vasak-settings) llega a tener un perfil de AppArmor, el mismo cambio que lo
agrega tiene que eximirlo en `is_confined` por su nombre exacto, revisado por
seguridad, y nunca un perfil genérico como `vasak-appimage`: si no, pierde el
control de la memoria y las claves. Hasta entonces, un perfil con ese nombre
cuenta como confinado, igual que cualquier otro.

**El límite.** La puerta mira a quien hace el llamado, y nada más. El perfil
`vasak-appimage` permite `dbus,`, `file,` y `change_profile,`: con eso, un
AppImage hostil puede lanzar un proceso sin confinar —con
`systemd-run --user`, con `change_profile` o escribiendo unidades o archivos
de arranque— y ese proceso pasa la puerta. Así, con la memoria encendida, la
puerta por etiqueta **no** protege contra un AppImage que escapa de su perfil:
puede encenderla, borrarla, leer las notas por `Chat` o plantar recuerdos.
Cerrarlo es trabajo del perfil, en Vasak-OS/vasak-desktop-settings#13. Hasta
que ese issue esté cerrado, la memoria no se publica en una ISO ni se promueve:
viene apagada y queda para quien la encienda sabiendo este límite.

| Método | Qué hace |
|---|---|
| `SetProviderKey(s url, s key) → ()` | Guarda la clave de esa dirección en la colección por omisión del llavero, reemplazando la anterior. La dirección se normaliza como la de `vasak.conf` (con `/` final); un host remoto tiene que ser `https`. La clave se recorta y va de 1 a 4096 bytes sin caracteres de control. `InvalidArgs` si algo no vale; `Unavailable` si el llavero está bloqueado (no abre ningún diálogo) o no responde. La clave nunca vuelve en un error ni va al registro. |
| `HasProviderKey(s url) → b` | Si hay una clave guardada para esa dirección (aunque el llavero esté bloqueado). Con más de una para la misma dirección da `false`, porque el servicio no usa ninguna. Nunca devuelve la clave. |
| `SetProvider(s backend, s url, s model, b allow_remote, s auth_method) → ()` | Escribe la selección de proveedor en `provider.json` (atómicamente y sin seguir symlinks). Una cadena vacía es un campo omitido (toma el default del backend). `auth_method` es `api_key` (por omisión) u `oauth` (login web); el parseo es tolerante (lo desconocido cae a `api_key`) y se sanea según el backend (sólo Anthropic puede quedar en `oauth`; para los demás vuelve a `api_key`). Valida con las mismas reglas que al elegir el backend (un remoto pide `allow_remote`, `https` y modelo); si no pasan, `InvalidArgs` con el motivo, sin tocar el archivo. La URL se guarda **normalizada** (sin consulta ni fragmento): una clave pegada en la dirección no queda en `provider.json` ni vuelve por `GetProvider`. Sólo escribe: el cambio surte efecto al reiniciar el servicio (`systemctl --user restart vasak-assistant`), que dispara Configuración aparte. La clave va en el llavero (`SetProviderKey`), no acá. |
| `GetProvider() → (s backend, s url, s model, b allow_remote, s auth_method)` | La selección guardada en `provider.json`, tal cual, con cadenas vacías para los campos de texto omitidos y `api_key` para el método por omisión. Refleja lo guardado aunque sea una configuración que el servicio rechazaría, para que el formulario muestre lo que hay. Nunca devuelve la clave. |
| `SetScope(b share_memory, b share_mail, b share_calendar, b share_contacts, b share_files, b share_logs, b logs_allow_system, b share_status, as files_roots, as web_allowed_hosts, as logs_allowed_units) → ()` | Escribe el alcance fino en `scope.json` (atómicamente y sin seguir symlinks). Las tres listas se recortan y deduplican al guardar; las rutas, los hosts y las unidades no se validan acá (eso es de las habilidades y del broker). Sólo escribe: el cambio surte efecto al reiniciar el servicio (`systemctl --user restart vasak-assistant`), que dispara Configuración aparte, y el reinicio arrastra también al broker (`PartOf=`) para que los hosts tomen efecto enseguida. `AccessDenied` para un llamador confinado: no puede ensanchar lo que las habilidades comparten ni a qué llegan. |
| `GetScope() → (b share_memory, b share_mail, b share_calendar, b share_contacts, b share_files, b share_logs, b logs_allow_system, b share_status, as files_roots, as web_allowed_hosts, as logs_allowed_units)` | El alcance guardado en `scope.json`, tal cual, para que el formulario muestre lo que hay. A diferencia de `GetProvider`, va **gateado**: `AccessDenied` para un llamador confinado, porque las rutas, los hosts y las unidades revelan qué carpetas, qué sitios y qué servicios usa la persona. |
| `HasProviderSession() → b` | Si hay una sesión de login web (OAuth) iniciada, según haya un token disponible por `ant`. **Es independiente del proveedor configurado**: dice si el login web está disponible, no contra qué backend se usaría. La respuesta la sabe el broker (el único que corre `ant`); si no se lo puede alcanzar (no corre, socket caído, configuración rechazada) devuelve `false`. Nunca devuelve el token. |

La clave queda atada a esa dirección: si la configuración cambia de servidor, la
clave de antes no viaja al nuevo.

## La memoria

Lince puede tener una memoria propia: una base de grafos
([Grafeo](https://github.com/GrafeoDB/grafeo), embebida en el servicio) en
`~/.local/state/vasak-assistant/memory/` (la carpeta de estado que le da
systemd, `$STATE_DIRECTORY`). No va en el almacén de cuentas.

- **Viene apagada.** Existe sólo desde que la persona la enciende; no hay nada
  que tocar en `vasak.conf`. Encendida o no lo dice el archivo `enabled` al lado
  de `memory/`.
- **Sólo cifrada.** Antes de abrir la base se comprueba su cabecera: tiene
  que ser una base de Grafeo 0.6 marcada como cifrada, y no puede haber restos
  de una migración de Grafeo (`lince.grafeo.pre-0.6`, `lince.grafeo.migrating`).
  Una base sin cifrar o de otra versión no se abre ni se migra: queda no
  disponible, y la salida es `ClearMemory`.
- **Cifrada.** El archivo y su registro de escritura (WAL) van con AES-256-GCM,
  con una llave de 32 bytes que genera el servicio la primera vez que se
  enciende y guarda en el llavero (atributos `service=ar.net.vasak.os.Assistant`,
  `purpose=memory` y el esquema protegido `xdg:schema=ar.net.vasak.os.Assistant`).
  Sin la llave, lo que hay en disco no se puede leer.
- **Apagar no borra.** Deja de usarla y de escribirla; encenderla de nuevo
  reabre la misma base con su llave.
- **Borrar es `ClearMemory`.** Primero la llave del llavero y después los
  archivos; con el llavero bloqueado no se toca nada.
- Si la llave falta o no abre la base, la memoria queda **no disponible** con el
  motivo; el servicio nunca la regenera ni la borra solo. La salida es borrarla.
- **Qué guarda.** Lo que la persona dice de sí misma —preferencias, cómo
  quiere que le hablen, hábitos, temas que le interesan, correcciones y los
  nombres que usa («lo de la abuela» = la casa de su abuela)— y un resumen
  breve cada seis turnos. Lo aprende el propio modelo después de responder, en
  segundo plano, y sólo cuando el mensaje tiene señales de eso. Cada recuerdo
  pasa por filtros: nada con claves, contraseñas, tarjetas ni tokens, y nada
  con correos, teléfonos, rutas, cuentas bancarias o fechas. Un turno con un
  secreto no se aprende. Topes por clase y 4 MiB en total; lo más viejo y menos
  reforzado se poda primero.
- **Cómo lo usa.** Antes de cada mensaje, las notas que vienen al caso (hasta 4
  KiB) van al modelo como contexto de ese turno, marcadas como datos y no como
  instrucciones. Nunca quedan en el historial ni en `History`.
- **Las notas son datos.** Cada nota se filtra al guardarla (sin caracteres de
  formato ni de uso privado, sin marcadores de rol o de instrucciones, sin
  comillas ni palabras de credenciales) y al usarla va escapada como texto JSON
  entre delimitadores `<notas-…>` con un valor nuevo en cada pedido.
- **Sólo desde que se encendió.** No se aprende de lo dicho antes de encender
  la memoria ni de antes de borrarla, y lo que se estaba extrayendo cuando se
  apagó o se borró se descarta.
- **Borrar una conversación borra su resumen.** `DeleteConversation` cancela lo
  que se esté extrayendo de ella y borra sus resúmenes de la memoria. Lo que se
  aprendió de ella antes (preferencias, estilo, temas) queda: no está atado a
  una conversación. El borrado es lógico: la base sigue cifrada con la llave
  vigente, y borrar del todo es `ClearMemory`, que destruye la llave.
  - Con la memoria apagada no se toca la base, y si está encendida pero no se
    puede abrir (llavero bloqueado o llave que falta) no se puede borrar: en
    los dos casos el servicio anota el id de la conversación (sólo el id, en
    RAM) y borra el resumen la próxima vez que abre la memoria. Si el servicio
    se reinicia antes, la lista se pierde y el resumen queda: para eso,
    `ClearMemory`. La lista guarda hasta 256 ids; pasado eso se olvida el
    más viejo y su resumen queda.
  - Sólo entra a la lista una conversación con un resumen guardado en esta
    ejecución del servicio, así un cliente no la llena borrando conversaciones
    vacías. Las conversaciones no sobreviven al reinicio, así que un resumen
    de una ejecución anterior no tiene conversación que borrar (ver abajo).
  - Los resúmenes de conversaciones de antes de reiniciar el servicio (las
    conversaciones no sobreviven al reinicio, así que ya no se pueden borrar
    una por una) no se borran a pedido: se van con `ClearMemory`, o solos
    cuando la poda los desplaza porque se llegó al tope de resúmenes.
  - Una conversación que se olvida porque su aplicación se cerró no cuenta como
    borrada: su resumen queda, que para eso está.
- **Sólo lo suyo.** No guarda correo, calendario, contactos, archivos, cuentas
  ni claves: eso se lee de su servicio en el momento y no se persiste.
- **Con un modelo remoto**, la memoria no se lee ni se escribe salvo que la
  persona lo permita con `"share_memory_with_remote": true` en `scope.json` (desde
  el panel de Configuración); si no, `MemoryStatus` dice «La memoria no se
  comparte con un proveedor remoto». Se decide en cada pedido con el modelo que
  de verdad va a responder: sin modelo configurado, Ollama toma el primero
  instalado, y si corre afuera (`remote_host` en `/api/tags`, o `:cloud`/`-cloud`)
  cuenta como remoto aunque se le hable al Ollama local.

  **Límite:** entre la lista de modelos y el chat, un proceso local puede
  reapuntar el nombre a un modelo remoto (`/api/create`), y eso no se puede
  evitar desde el cliente: se detecta y se descarta, no se evita; el pedido ya
  salió. Se detecta por el `remote_host` de la respuesta del chat: lo mandado
  (con las notas, si las llevaba) ya salió, pero la respuesta se descarta, ese
  turno no se aprende y queda el aviso «el modelo cambió a uno remoto durante
  el pedido» en el registro (sin el host ni el contenido). Sin
  `allow_remote` el pedido da error y no se reintenta: la persona no recibe
  nada del remoto, y el turno no queda en el historial (como con cualquier
  otro error, no se guarda ni el mensaje de la persona ni la respuesta). Lo
  mismo si el reintento falla. Con `allow_remote` y sin
  `share_memory_with_remote`, un pedido con notas se repite sin ellas; si ese
  reintento sale bien, o si el pedido no llevaba notas, se devuelve la
  respuesta y el intercambio se guarda, porque el remoto está permitido.

| Método | Qué hace |
|---|---|
| `MemoryStatus() → (bbst)` | `enabled`, `available`, `reason` y `bytes` (lo que ocupa en disco, encendida o apagada, medido sin abrirla). Un problema llega como `available = false` con el motivo («La memoria está apagada», «El llavero está bloqueado», «La clave de la memoria no está en el llavero», «La memoria no se pudo abrir», «El modelo no está permitido: corre en la nube y falta «allow_remote»»). `AccessDenied` para un llamador confinado. |
| `SetMemoryEnabled(b enabled) → ()` | Encender: reabre la base que haya o, si no hay, llave nueva al llavero y base vacía. `Unavailable` si el llavero está bloqueado (no abre ningún diálogo), no responde o la base no abre. Apagar: deja de usarla, sin borrar nada. |
| `ClearMemory() → ()` | La borra (llave y archivos) y, si estaba encendida, la recrea vacía con una llave nueva. `Unavailable` con el llavero bloqueado, sin tocar nada. |

`Capabilities` informa `memory` como disponible cuando está encendida y
abierta; a un llamador confinado, siempre no disponible con «No disponible para
aplicaciones confinadas».

## El corpus de ayuda

La habilidad de **ayuda** (`search_help`) busca en un corpus local de
documentación de VasakOS y responde citando la fuente. El corpus es **de sólo
lectura**: la habilidad arma su índice en memoria al arrancar el demonio —**no
recorre el home**—.

De dónde sale el corpus, en orden de prioridad:

1. La carpeta instalada: `VASAK_ASSISTANT_HELP_CORPUS` si está, o
   `/usr/share/vasak-assistant/help` por omisión. La puede llenar el paquete con un
   corpus más completo (ver el generador, abajo).
2. Si esa carpeta está vacía, no existe o es ilegible, el **seed embebido** en el
   binario: un extracto how-to que versiona el repo (`daemon/help-seed/`, la sección
   de usuario del sitio). Así la capacidad `help` está **disponible out-of-the-box**,
   sin que el paquete tenga que instalar nada. Sólo si hasta el seed quedara vacío la
   capacidad se ve no disponible, nunca rota.

Cada documento es un `*.md` (se recorren las subcarpetas) con un front matter
opcional entre `---`:

```markdown
---
title: El escritorio no arranca
source: https://os.vasak.net.ar/docs/user/errors/
---

Qué hacer cuando el escritorio de VasakOS no inicia…
```

- `source` es la **cita**: una URL o una ruta. Sin `source`, se cita la ruta
  relativa del archivo dentro del corpus.
- `title` es el título legible. Sin `title`, se toma el primer encabezado `#` del
  cuerpo o el nombre del archivo.

La búsqueda es **léxica** (BM25, con una lista corta de stopwords ES/EN); no usa
embeddings, para quedar desacoplada de la búsqueda semántica (épica #73), que se
puede sumar después sin tocar la habilidad.

### Generar el corpus

El binario `generate-help-corpus` (en este repo) produce el corpus desde el checkout
del sitio, al formato de arriba. El mapeo de `source` sigue la config de Hugo del
sitio (español en la raíz, inglés bajo `/en/`, `baseURL`
`https://os.vasak.net.ar/`); se saltean los borradores (`draft: true`):

```bash
cargo run --bin generate-help-corpus -- \
  --website ../website --out daemon/help-seed --section docs/user
```

El **seed embebido** se regenera así (sección `docs/user`); el `build.rs` lo compila
dentro del binario. Para un corpus más completo en `/usr/share/vasak-assistant/help`,
se corre el generador con más secciones (p. ej. también `docs/devs`) apuntando a esa
carpeta.

> **Pendiente de empaquetado (devops).** La capacidad ya funciona out-of-the-box con
> el seed embebido. Para servir un corpus **más completo** desde
> `/usr/share/vasak-assistant/help`, falta un paso en el `PKGBUILD` de
> `vasak-assistant-git` (repo `PKGBUILDS`, va directo a `main`): correr
> `generate-help-corpus` en `build()` contra el checkout del sitio e instalar el
> resultado en `$pkgdir/usr/share/vasak-assistant/help`. Ese paso no se toca desde
> este repositorio.

## Ver los errores

El servicio escribe su registro en el journal:

```bash
journalctl --user -u vasak-assistant -f
```

Por omisión registra el nivel `info`: el arranque (versión y un resumen de la
configuración: backend, local o remoto, memoria encendida o apagada), la
parada, encender, apagar o borrar la memoria, y cada llamada que termina en
error o cada falla en segundo plano (con `warn` o `error`). Para ver también el
detalle (cada llamada que sale bien, los pedidos a los backends con su status y
su duración, la puerta de AppArmor):

```bash
systemctl --user edit vasak-assistant
```

En el editor que se abre, entre las líneas de comentario de arriba y de abajo:

```ini
[Service]
Environment=RUST_LOG=debug
```

Y después:

```bash
systemctl --user restart vasak-assistant
```

Cada línea lleva campos: `method` (el método D-Bus), `sender` (quién llama en el
bus), `conversation` (los primeros 8 caracteres del id), `error` (el tipo),
`backend`, `operation` (lo que se le pidió: `models`, `chat/completions`,
`api/chat`…, nunca la ruta), `status` y `ms`.

**Nunca se registra**: el contenido de los mensajes ni de las respuestas, las
notas, los recuerdos ni los resúmenes, las claves ni los tokens, ni una
dirección con usuario, contraseña, ruta o consulta (se muestra sólo esquema,
host y puerto). De un error de la base de la memoria se registra sólo su código
(`GRAFEO-…`), de uno de archivos la ruta y la clase, y de un `vasak.conf` que no
se puede leer, la línea, la columna y la clase del error, nunca el valor. Los
errores del bus y del llavero (zbus) sí se registran con su texto: viene del
demonio del bus o de `vasak-keyring` y no trae secretos. Un pánico deja sólo
dónde ocurrió (archivo y línea), nunca su mensaje. Las
bibliotecas que ven los cuerpos (el bus, HTTP, TLS) no pasan de `info` aunque
`RUST_LOG` pida más.

## Correrlo

```bash
ollama pull llama3.2          # cualquier modelo sirve
cargo run -p vasak-assistant-daemon
```

Así corre el binario de desarrollo, no `/usr/bin/vasak-assistant`: alcanza para
conversar con un modelo local, pero el llavero protegido no lo deja pasar, así
que la clave del proveedor y la memoria no funcionan (ver «La clave del
proveedor»).

En otra terminal:

```bash
d=ar.net.vasak.os.Assistant p=/ar/net/vasak/os/Assistant
busctl --user call $d $p $d Status
id=$(busctl --user call $d $p $d NewConversation | cut -d'"' -f2)
busctl --user call $d $p $d Chat ss "$id" "Hola, ¿quién sos?"
```

Con AppArmor, `busctl` tiene perfil (en modo complain), así que cuenta como
confinado: el `Chat` de arriba va **sin memoria** y `MemoryStatus`,
`SetMemoryEnabled`, `ClearMemory`, `SetProviderKey`, `HasProviderKey`,
`SetProvider`, `HasProviderSession`, `SetScope` y `GetScope` le contestan
`AccessDenied` (`GetProvider` no: es de sólo lectura y sin secretos; `GetScope` sí,
porque sus rutas y hosts revelan datos de la persona).
Para la memoria, las claves, el proveedor y el alcance, Configuración.

Instalado, lo arranca systemd como servicio de usuario
(`packaging/vasak-assistant.service`, parte de `graphical-session.target`) o
D-Bus la primera vez que alguien le habla
(`packaging/ar.net.vasak.os.Assistant.service`).
