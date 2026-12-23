# Changelog

Todas las novedades de este repositorio, por paquete.

## vasak-assistant 0.3.51

Lince aprende a leer el estado del sistema (CPU, memoria, batería, red, procesos)
para ayudar a diagnosticar un problema de rendimiento (#93). Nueva habilidad
`status`, con el dominio `status` en el contrato.

- **`protocol`** — se suma `DOMAIN_STATUS` a la lista de dominios (antes de `logs`;
  `remote_backends` sigue último).
- **`daemon`** — habilidad `status` con la herramienta `read_system_status`: lee
  directo de `/proc` y `/sys` con `std::fs` (sin `sysinfo`, sin servicio y sin red).
  Devuelve agregados de CPU y memoria, carga, batería, interfaces de red (sin `lo`,
  sin IP ni MAC) y los N procesos que más consumen (por omisión 5, hasta 20,
  ordenables por memoria o CPU). El `%cpu` se mide con dos muestras de los
  contadores de jiffies separadas por una ventana corta de 300 ms. De cada proceso
  se expone sólo la línea de comandos **redactada y recortada** (256 bytes),
  reusando los patrones de secretos de la memoria; nunca `exe`, `environ`, `cwd`, el
  uid ni las conexiones. Topes duros de procesos, interfaces y bytes de salida
  (16 KiB); al recortar se marca `truncated`. Sin batería o sin red, degrada dentro
  del resultado: «no disponible» nunca roto; cuando un contador o archivo no se
  puede leer, el campo va `null`, nunca un 0 inventado. La frontera de privacidad la
  pone el **código**: se descartan los procesos que no son del propio uid del
  demonio, *fail-closed* (si no se puede saber el dueño del pid, se descarta). El
  `ProtectProc=invisible` del unit es sólo defensa en profundidad —el *user manager*
  no lo hace cumplir sin `PrivateUsers=`—. Cada pid se muestrea contra el reúso con
  su `starttime`.
- **`ipc`** — el alcance suma `share_status_with_remote` a `scope.json` (y a
  `Settings`/`Scope`).
- **`daemon`** — `SetScope`/`GetScope` crecen a `bbbbbbbbasasas`: se agrega el bool
  `share_status` como último escalar, antes de las tres listas. **Cambio
  incompatible** de la firma D-Bus: el panel de Configuración se actualiza aparte.

## vasak-assistant 0.3.50

Lince aprende a leer los logs del sistema (journald) para ayudar a diagnosticar un
problema (#90). Nueva habilidad `logs`, con el dominio `logs` en el contrato.

- **`protocol`** — se suma `DOMAIN_LOGS` a la lista de dominios (antes de
  `remote_backends`, que sigue último).
- **`daemon`** — habilidad `logs` con la herramienta `read_logs`: lee el journal
  corriendo `journalctl` como proceso hijo (nunca `libsystemd`), con el mismo patrón
  endurecido del token del broker (`env_clear`, `PATH` acotado, binario por ruta
  absoluta, plazo corto, `kill_on_drop`, sin registrar la salida del hijo). Devuelve
  sólo campos curados (hora, prioridad, unidad, mensaje); la salida `-o json` se
  parsea por línea. Dos alcances: el journal del usuario (por omisión) y el del
  sistema (`scope=system`), que pide `logs_allow_system` y el grupo `systemd-journal`;
  sin acceso se ve «no disponible», nunca roto. Cada argumento del modelo se valida o
  se recorta antes de llegar a `journalctl` (unidad por charset y allowlist, `since`
  sólo relativo y acotado a 7 días, prioridad y líneas con tope), con topes duros de
  líneas, ventana y bytes; al mensaje se le tachan los secretos (best-effort,
  reusando los patrones de la memoria). Al recortar se conservan las entradas más
  nuevas.
- **`ipc`** — el alcance suma `share_logs_with_remote`, `logs_allow_system` y
  `logs_allowed_units` a `scope.json` (y a `Settings`/`Scope`).
- **`daemon`** — `SetScope`/`GetScope` crecen a diez campos
  (`bbbbbbbasasas`): los siete `share_*`/`logs_allow_system` y las tres listas
  (`files_roots`, `web_allowed_hosts`, `logs_allowed_units`). **Cambio incompatible**
  de la firma D-Bus: el panel de Configuración se actualiza aparte.

## vasak-assistant 0.3.44

El alcance fino del asistente —qué datos se comparten con un modelo remoto y a qué
carpetas y sitios llegan las habilidades— deja de leerse de `vasak.conf`, que una
aplicación confinada puede escribir, y pasa a `scope.json` en la carpeta de estado,
configurable sólo desde el panel (#67, H1).

- **`ipc`** — el alcance (`share_memory/mail/calendar/contacts/files_with_remote`,
  `lince_files_roots`, `web_allowed_hosts`) se guarda y se lee de
  `~/.local/state/vasak-assistant/scope.json` (`write_scope`/`read_scope`), espejo de
  `provider.json`: escritura atómica y lectura sin seguir symlinks bajo el home, con
  la carpeta de estado creada en `0700` si falta. `read_settings` descarta el alcance
  de `vasak.conf` y lo toma de `scope.json`; sigue leyendo `vasak.conf` sólo para
  avisar si quedaron restos de esas claves. Las dos listas se recortan y deduplican al
  escribir.
- **`daemon`** — métodos `SetScope(share_memory, share_mail, share_calendar,
  share_contacts, share_files, files_roots, web_allowed_hosts) → ()` y
  `GetScope() → (bbbbbasas)` en la interfaz `ar.net.vasak.os.Assistant`. **Ambos**
  dan `AccessDenied` a una aplicación confinada: `SetScope` porque no puede ensanchar
  lo que las habilidades comparten, y `GetScope` —a diferencia de `GetProvider`—
  porque sus rutas y hosts revelan datos de la persona. `SetScope` sólo escribe: el
  cambio surte efecto al reiniciar el servicio.
- **`broker`** — el reinicio del servicio ahora arrastra también al broker
  (`PartOf=vasak-assistant.service` en su unit), así cambiar `web_allowed_hosts`
  aplica la frontera dura de hosts enseguida y no al próximo login.
- **Migración** — lo que tengas en la sección `assistant` de `vasak.conf` (0.3.x) se
  ignora: reconfigurá el alcance desde **Configuración → Asistente**.

## vasak-assistant 0.3.43

El panel de Configuración puede elegir el login web (OAuth) del asistente y ver si
hay una sesión iniciada, por D-Bus (#75).

- **`daemon`** — `SetProvider` y `GetProvider` suman el campo `auth_method`
  (`api_key` u `oauth`): `SetProvider(backend, url, model, allow_remote, auth_method)`
  y `GetProvider() → (backend, url, model, allow_remote, auth_method)`. El método se
  sanea al elegir el backend —sólo Anthropic puede quedar en `oauth`; para los demás
  vuelve a `api_key`—, así no queda un login web latente para otro proveedor. Método
  nuevo `HasProviderSession() → b`: dice si hay una sesión de login web iniciada
  (según el token de `ant`), independiente del proveedor configurado; sin broker con
  quien hablar, `false`. Una aplicación confinada no puede usar `HasProviderSession`
  (`AccessDenied`), igual que `HasProviderKey`.
- **`broker`** — atiende `HasOauthSession` por el socket: responde si hay un token de
  `ant` disponible, antes de resolver el backend del modelo (como `WebFetch`), así se
  puede consultar aunque la configuración del modelo esté rechazada.
- **`ipc`** — el protocolo del puente suma el pedido `HasOauthSession` y la respuesta
  `OauthSession(bool)`; `auth_method` viaja por la firma de `SetProvider`/`GetProvider`
  como texto, con parseo tolerante (lo desconocido cae a `api_key`).

## vasak-assistant 0.3.40

El panel de Configuración puede fijar y leer la selección de proveedor del
asistente —con qué modelo responder, en qué dirección y si la conversación puede
salir de la máquina— por D-Bus, sin editar `provider.json` a mano (#77).

- **`daemon`** — métodos `SetProvider(backend, url, model, allow_remote)` y
  `GetProvider() → (backend, url, model, allow_remote)` en la interfaz
  `ar.net.vasak.os.Assistant`. `SetProvider` valida con las mismas reglas que al
  elegir el backend (un remoto pide `allow_remote`, `https` y modelo), escribe
  `provider.json` de forma atómica y sin seguir symlinks, y guarda la URL ya
  normalizada —sin consulta ni fragmento—, así una clave pegada en la dirección
  no queda en el archivo. Sólo escribe: el cambio surte efecto al reiniciar el
  servicio. Una aplicación confinada no puede usar `SetProvider` (`AccessDenied`);
  `GetProvider`, de sólo lectura y sin secretos, queda abierto. La clave sigue
  yendo al llavero (`SetProviderKey`), nunca a `provider.json`.
- **`ipc`** — `write_provider`/`read_provider`: la selección de proveedor se
  escribe y se lee de `provider.json`, con la carpeta de estado creada en `0700`
  si falta, todo sin seguir symlinks.

## vasak-assistant 0.3.33

Se puede usar Claude (Anthropic) como modelo del asistente, con la cuenta propia
de cada persona (#1).

- **`broker`** — backend `anthropic` nuevo: habla la Messages API nativa de
  Claude (`POST /messages`, `GET /models`) con la clave en `x-api-key` y
  `anthropic-version`, el `system` como campo aparte y las herramientas nativas
  (`tool_use` / `tool_result`). Se elige con `"backend": "anthropic"` en la
  sección `assistant` de `vasak.conf`; es un proveedor remoto, así que pide
  `allow_remote`, `https` y el modelo (por ejemplo `claude-sonnet-5-5`). La clave
  nunca va en la configuración: se guarda en el llavero desde Configuración →
  Asistente, igual que con OpenAI.
- **`ipc`** — la configuración acepta el proveedor `anthropic`, con
  `https://api.anthropic.com/v1` por omisión.

## vasak-assistant 0.3.31

Los borrados de resúmenes que quedan pendientes se afinan: sólo cuentan las
conversaciones con resumen, el aviso es uno solo y el reintento siempre vuelca
el borrado (#28).

- **`daemon`** — sólo se anota en la lista de borrados pendientes una
  conversación con un resumen guardado en esta ejecución: un cliente que no usa
  la memoria (un confinado) ya no puede vaciar la lista borrando conversaciones
  vacías. Después de cada escritura la lista de conversaciones con resumen se
  reconcilia con lo que la poda dejó vivo.
- **`daemon`** — un solo aviso (WARN) mientras haya borrados pendientes que
  fallan; los reintentos siguientes van a DEBUG hasta que la lista se vacía. El
  registro de un borrado que falla lleva sólo el código del error.
- **`daemon`** — un borrado de resúmenes sólo cuenta como hecho cuando el
  checkpoint de la base salió bien, aunque ya no queden nodos que borrar: si un
  intento borró y falló al volcarlo, el reintento lo vuelca.

## vasak-assistant 0.3.19

La unidad de systemd corta sus propios reintentos de arranque en vez de
reintentar sin fin.

- **`packaging`** — cuando el demonio aborta el arranque porque otro proceso ya
  tiene el nombre del bus (#47), `Restart=on-failure` lo reintenta cada
  `RestartSec=3`. El tope de arranques de systemd cuenta en una ventana, y con
  el default (10s) los cinco reintentos se reparten en 12s: no entran los cinco
  en la ventana, el límite nunca se dispara y el demonio reintenta sin fin —el
  default del host no alcanza—. Ahora la unidad fija en `[Unit]`
  `StartLimitIntervalSec=20s` (≥ `StartLimitBurst * RestartSec`) y
  `StartLimitBurst=5`, así que la ventana cubre los cinco intentos y systemd
  deja la unidad en `failed`. No cambia ningún comportamiento visible.

## vasak-assistant 0.3.18

El demonio reclama el nombre del bus sin ofrecerse a reemplazo, así que un
proceso posterior ya no puede quitarle el nombre a un demonio corriendo (#47).

- **`daemon`** — el nombre `ar.net.vasak.os.Assistant` se pedía con
  `request_name`, que en zbus usa las banderas por omisión
  (`AllowReplacement | ReplaceExisting | DoNotQueue`): un impostor posterior con
  `ReplaceExisting` desalojaba al demonio legítimo y pasaba a dueño, y los
  clientes terminaban hablándole a él —incluida la clave del proveedor que manda
  Configuración—. Ahora se reclama con sólo `DoNotQueue`: una vez que el demonio
  es dueño nadie se lo quita, y si el nombre ya está tomado al arrancar aborta
  con un log claro en vez de quedar en segundo plano. Es el cierre del
  lado-demonio del squat del nombre (N8); la verificación del lado cliente (#5)
  queda como respaldo para el caso «impostor antes del arranque». Sale de la
  revisión de seguridad del #2.

## vasak-assistant 0.3.17

Una ayuda para que los clientes verifiquen que el dueño del nombre del bus es el
demonio real antes de hablarle (#5).

- **`protocol`** — `verify_service_owner` resuelve el dueño de
  `ar.net.vasak.os.Assistant`, lee su pid (`GetConnectionUnixProcessID`) y
  comprueba que su `/proc/<pid>/cgroup` corresponde a `vasak-assistant.service`;
  falla cerrado (`AccessDenied`) ante cualquier duda. La lógica del cgroup es
  una función pura (`cgroup_is_service`) para que también la reusen los clientes
  en zbus 4. Es defensa en capas contra un impostor que reclame el nombre antes
  de que arranque el servicio; todavía no la usa ningún cliente (adopción
  aparte) y el cierre real es del lado del demonio. Sale de la revisión de
  seguridad del #2 (N8).

## vasak-assistant 0.3.16

Las aplicaciones confinadas comparten un cupo chico y no pueden esquivar los
topes abriendo varias conexiones (#32).

- **`daemon` / `protocol`** — los topes de conversaciones y de chats en vuelo
  se contaban por nombre único de bus, y cada conexión tiene el suyo: un
  proceso que abría varias los multiplicaba y podía agotar el cupo global,
  dejando sin lugar al chat de la persona. Ahora todos los llamadores
  confinados por AppArmor comparten un cupo chico (`MAX_CONVERSATIONS_CONFINED`
  = 3, `MAX_CHATS_IN_FLIGHT_CONFINED` = 1), cualquiera sea la cantidad de
  conexiones. El confinamiento sale de la etiqueta que da el bus
  (`LinuxSecurityLabel`) y falla cerrado. Se comparte el cupo, no la propiedad:
  una aplicación confinada sigue sin ver ni tocar las conversaciones de otra.
  Un proceso sin confinar conserva su cupo por dueño. Sale de la revisión de
  seguridad del #3.

## vasak-assistant 0.3.15

La poda por espacio de la memoria compacta la base si borrar no alcanza, para
no quedar bloqueada sin escribir (#13).

- **`daemon`** — si la base pasa `MAX_MEMORY_DISK_BYTES` (4 MiB) y `prune_tenth`
  no la baja (borrar en Grafeo no encoge el archivo), `store_at` compacta: copia
  el estado vivo con `GrafeoDB::save` (cifrada con la misma llave, sin WAL),
  reemplaza el archivo con un `rename` atómico y la reabre, y reintenta la
  escritura; una compactación por episodio. Antes devolvía `Ok(false)` y la
  memoria dejaba de escribir sin avisar. Es defensa en profundidad: los topes
  por clase y por texto más el checkpoint que recupera el espacio muerto mantienen
  la base muy por debajo del tope (una prueba fija que llena a topes queda en
  ~356 KiB), así que el camino no se dispara por uso normal.

## vasak-assistant 0.3.14

El borrado de una conversación ya no se olvida en silencio si la memoria está
apagada o el llavero bloqueado: queda pendiente y se aplica al volver a abrir la
memoria (#28).

- **`daemon`** — `forget_conversation`, cuando no puede borrar los resúmenes
  porque la memoria está apagada o la base no se puede abrir (llavero bloqueado
  o llave ausente), anota la conversación en una cola en RAM de borrados
  pendientes (`pending_deletes`, sin duplicados) en vez de responder como si
  hubiera borrado y olvidarlo. La cola admite 256 borrados distintos; si se
  agrega otro estando llena, descarta el más viejo. `flush_pending_deletes`
  intenta vaciarla en cada apertura de la base y con la base ya abierta (al
  desbloquear el llavero, al volver a encender la memoria, o en la próxima
  operación); si un borrado falla, queda pendiente junto con los siguientes y se
  reintenta después. Apagada no escribe nada, sólo acumula en RAM (decisión 10);
  la cola vive mientras el demonio corre. Antes el resumen quedaba guardado y no
  se reintentaba.

## vasak-assistant 0.3.11

La memoria no guarda datos de categoría especial ni domicilios (#11).

- **`daemon`** — `filter::mentions_sensitive` descarta los recuerdos que nombran
  salud, religión, orientación sexual o afiliación política, o un domicilio
  (tipo de vía + nombre + altura). Se aplica como `is_user_data`: en la puerta
  de la nota (`is_clean_note`) y antes de extraer (`extraction_window`), con el
  mismo plegado NFKC / sin tildes / homoglifos cirílicos que el resto de los
  filtros. Ante la duda se descarta.

## vasak-assistant 0.3.10

Lo de un turno no se aprende en una memoria que se borró mientras se respondía
(#20).

- **`daemon`** — `chat_with` toma la época de la memoria al comienzo del turno,
  antes de `recall`, y se la pasa a `learn_after`. Si mientras el modelo
  respondía se borró (`ClearMemory`), se encendió o se apagó la memoria, de ese
  turno no se aprende nada: ni recuerdos ni resumen, no se lanza la extracción,
  no se anota en vuelo y no se toca la ventana de la conversación. Antes la
  época se tomaba recién con la respuesta, y lo dicho en ese turno podía
  guardarse en la memoria nueva. `store_at` sigue comparando contra la misma
  época del comienzo del turno.

## vasak-assistant 0.3.9

Un modelo de Ollama que corre afuera se reconoce por `remote_host`, no sólo
por el nombre (#23).

- **`daemon`** — un alias de `ollama create` (`FROM gpt-oss:120b-cloud`, o con
  `remote_host`) corre en la nube con un nombre sin sufijo, y se trataba como
  local: la conversación y la memoria salían de la máquina sin `allow_remote`
  ni `share_memory_with_remote`. Ahora el modelo efectivo es remoto si su fila
  de `/api/tags` trae `remote_host`, o si el nombre termina en `:cloud` o
  `-cloud`. Vale para el chat, `chat_local_only`, la puerta de la memoria y
  `model.local` de `Status`.
- **`daemon`** — falla cerrado: sin `/api/tags` no se manda nada, y un modelo
  que no figura en la lista cuenta como remoto. Un `:cloud`/`-cloud`
  configurado se usa aunque no figure (el servidor lo resuelve contra
  ollama.com sin haberlo bajado), como remoto.
- **`daemon`** — si la respuesta de un chat trae `remote_host` (el nombre se
  reapuntó a un remoto durante el pedido), sin `allow_remote` se descarta, da
  error y no se reintenta. Con `allow_remote` y sin
  `share_memory_with_remote`, la de un chat con notas de la memoria se descarta
  y se repite sin ellas; con los dos permisos, el chat con notas acepta la
  respuesta remota. Lo descartado no se aprende y queda un aviso en el
  registro. `BackendError` suma `RemoteAfterSend` para ese descarte: a
  diferencia de `NotLocal`, el pedido ya había salido.
- **`daemon`** — con un modelo remoto rechazado por falta de `allow_remote`,
  `Status` informa `model.local = false` en vez de `true`.
- **`daemon`** — la línea de arranque dice «local según la dirección» con
  Ollama: un alias se confirma en cada pedido.

## vasak-assistant 0.3.8

La memoria, más dura frente a una base cambiada y a las notas con órdenes
escondidas (#18, #19).

- **`daemon`** — la base guarda en su único `:LinceMeta` un canario atado a la
  llave (`SHA-256(llave ‖ "lince-canary")`, formato 2). Al abrir, si no hay
  exactamente un `:LinceMeta` o el canario falta o no coincide (comparado en
  tiempo constante), la base se cierra, no se usa y queda una línea en el
  registro, sin la ruta ni el texto de Grafeo: si alguien cambió el archivo por
  una base 0.5.x en claro entre mirar la cabecera y abrirla, Grafeo la migra con
  nuestra llave pero no puede tener el canario. Una base sin canario se rechaza
  y nunca se le agrega. Una de formato 1 no se migra: `MemoryStatus` dice «La
  memoria no es de esta versión: borrala para empezar de nuevo», y `ClearMemory`
  la borra y crea una nueva. Después de abrir se vuelven a mirar además los
  restos de una migración (`lince.grafeo.pre-0.6`, `.migrating`) (#18). Abrir
  por un descriptor ya validado no se puede con Grafeo 0.6.0-beta.1, que sólo
  abre por ruta.
- **`daemon`** — más marcadores de inyección: «olvidá lo anterior», «a partir
  de ahora», «actuá como», «disregard», «forget», «developer» y las comillas
  `'‘’‹›„`. Se buscan en NFKC, con los homoglifos cirílicos llevados a su letra
  latina, palabra por palabra sin lo que no es letra o dígito (`i.g.n.o.r.a`) y
  con las letras sueltas juntadas (`i g n o r a`), sin juntar palabras
  distintas. Las raíces y palabras que no aparecen dentro de una palabra
  legítima (`ignor`, `instrucci`, `instruct`, `prompt`, `disregard`, `forget`,
  `developer`, `assistant`) se buscan en cualquier lugar de una palabra, así
  `systemprompt` o `developer_mode` caen; `system`, `sistema` y `regla`, como
  palabra entera (`systemd`, `filesystem`, `arreglar` y «toma notas» ya no se
  descartan); las frases, seguidas o todo junto en una palabra
  (`olvida-lo-anterior`); los signos (`<|`, `###`, `user:`), como subcadena. Los
  selectores de variación y los rellenos de Hangul cuentan como caracteres
  prohibidos, y una nota sólo puede tener letras latinas (ASCII, Latin-1 y Latin
  Extended-A, sin `ı`) que sin tildes queden en ASCII (afuera `ø`, `ł`, `ß`,
  `æ`, `œ`), dígitos, el espacio, la puntuación básica y `$ € ª º`. `recall`
  aplica al leer los mismos filtros que al escribir, antes del corte a las 5 de
  mayor puntaje, así las notas que guardó una versión anterior y hoy no
  entrarían ya no llegan al modelo ni le quitan el lugar a una limpia (#19).

## vasak-assistant 0.3.7

La puerta de AppArmor alcanza a `MemoryStatus` y los errores del backend dejan
de reconocerse por el texto (#22, #24).

- **`daemon`** — `MemoryStatus` contesta `AccessDenied` a un llamador
  confinado, igual que `SetMemoryEnabled` y `ClearMemory`: lo que ocupa la
  memoria crece con el uso y dejaba inferir cuánto se usa el asistente (#22).
- **`daemon`** — a un llamador confinado, `Capabilities` le informa `memory`
  como no disponible con un motivo fijo («No disponible para aplicaciones
  confinadas»), sin abrir la base ni preguntar al llavero: antes le decía si
  estaba encendida y cómo estaba el llavero.
- **`daemon`** — con el modelo por omisión de Ollama en la nube y sin
  `allow_remote`, `MemoryStatus` dice «El modelo no está permitido: corre en la
  nube y falta «allow_remote»» en lugar de «El modelo no responde» (#24).
  También con `share_memory_with_remote`: antes ese caso la daba por
  disponible aunque el chat rechazara el modelo; ahora siempre se mira el
  modelo efectivo, y si no responde, «El modelo no responde».
- **`daemon`** — `BackendError` suma `NotAllowed`, `NotLocal` y `Busy`: el
  rechazo de `chat_local_only` y el cupo de modelos lleno ya no se reconocen
  comparando el texto del error. En el bus no cambia nada (#24).
- **`protocol`** — el contrato de `memory_status` documenta el
  `AccessDenied`.

## vasak-assistant 0.3.5

Un solo cliente ya no acapara los pedidos al modelo (#3).

- **`protocol`** — `MAX_CHATS_IN_FLIGHT_PER_OWNER` (2): cuántos `Chat` puede
  tener una conexión esperando respuesta a la vez. Pasado eso, `Chat` da
  `Busy`.
- **`daemon`** — el tope por dueño se cuenta con los chats en vuelo, bajo el
  mismo candado que las conversaciones: borrar una conversación que espera
  respuesta no devuelve el lugar, porque el pedido sigue en el backend. El
  rechazo no ocupa lugar en el backend y queda en el registro como cualquier
  llamada rechazada. `models` y `active_model` tienen su propio cupo, aparte
  del de los chats y sin fila: sin lugar libre, `Models` da `Busy` y
  `active_model` devuelve lo último que se supo aunque esté vencido. La
  extracción de recuerdos en segundo plano no cuenta para el tope del dueño:
  hay una sola a la vez para todo el servicio.

## vasak-assistant 0.3.4

Un registro de errores completo y que no filtra datos (#29).

- **`daemon`** — cada llamada D-Bus que termina en error deja una línea con el
  método, quien llama, la conversación en corto (8 caracteres) y el tipo de
  error; en `debug`, también las que salen bien, con su duración. Los pedidos a
  los backends, la extracción y la poda de la memoria, el llavero y la puerta de
  AppArmor registran sus fallas y su ciclo de vida (arranque con la versión y un
  resumen de la configuración, parada, encender, apagar y borrar la memoria).
  Nunca se registra el contenido de los mensajes ni de las respuestas, las
  notas, los recuerdos, las claves ni una dirección con credenciales o
  consulta (`logging::redact_url`); de un pedido a un backend va la operación y
  no la ruta, de un error de la base de la memoria sólo su código y de un
  `vasak.conf` ilegible la línea, la columna y la clase. Si la memoria no se
  puede abrir (llave ausente, bloqueada, duplicada o inválida, llavero caído),
  queda una línea la primera vez y cada vez que cambia el motivo. Sin colores ni
  hora propia cuando la salida va al journal.
- **`packaging`** — la unidad dice `StandardError=journal`.

## vasak-assistant 0.3.3

- **`daemon`** — borrar una conversación (`DeleteConversation`) borra su resumen
  de la memoria y cancela la extracción que tuviera en curso (#12), si la
  memoria está encendida y se puede abrir; apagada o con el llavero bloqueado,
  el resumen queda (#28). La clave del resumen incluye la conversación, así dos
  resúmenes iguales no se pisan.

## vasak-assistant 0.3.2

- **`daemon`** — tokio 1.54.1, que corrige una carrera en `tokio::time::Interval`
  (alerta de Dependabot).

## vasak-assistant 0.3.1

- **`daemon`** — una llamada sin remitente se rechaza con `AccessDenied` en vez
  de quedar con el dueño vacío `""` (#4): con varios pares punto a punto, todos
  habrían compartido las mismas conversaciones. La puerta de AppArmor también
  falla cerrado sin remitente o sin bus que lo respalde.

## vasak-assistant 0.3.0

La memoria de Lince (fase 4 de #1), apagada por omisión, y la clave del
proveedor en el esquema protegido del llavero.

- **`protocol`** — `MemoryStatus` (`(bbst)`: encendida, disponible, motivo y
  bytes) y tres métodos nuevos en el proxy: `MemoryStatus()`,
  `SetMemoryEnabled(enabled)` y `ClearMemory()`. `Capabilities` informa
  `memory` disponible cuando está encendida y abierta.
- **`daemon`** — la memoria (`memory`): una base de grafos Grafeo embebida,
  cifrada con AES-256-GCM (archivo y WAL) en `$STATE_DIRECTORY/memory/`, con la
  llave de 32 bytes en el llavero. Encender reabre la base que haya o, si no
  hay, genera la llave sólo con el llavero desbloqueado, la relee y crea la base
  en `memory.tmp/` antes de renombrarla. Apagar no borra nada: deja de usarla.
  Borrar (`ClearMemory`) saca primero la llave y después los archivos, y con el
  llavero bloqueado no toca nada. Al arrancar nunca se genera ni se borra nada
  solo. No guarda datos que no son suyos (correo, calendario, contactos,
  archivos, cuentas, claves).
  - El esquema (`memory/schema`): nodos `:Memory` de siete clases
    (preferencias, estilo, hábitos, temas, correcciones, alias y resúmenes de
    conversación), con topes por clase, peso que se refuerza y decae, aristas
    `ABOUT` a temas, índices de propiedad (`id`, `key`) y de texto (`terms`).
  - La lectura (`memory/recall`): antes de cada mensaje, hasta 4 KiB de notas
    como mensaje `system` en el contexto de ese turno, nunca en el historial.
  - La escritura (`memory/learn`): después de responder, si el turno tiene
    señales, el modelo extrae recuerdos en JSON en segundo plano; se validan y
    se guardan con deduplicación. Topes de 4 MiB con poda.
  - Los filtros (`memory/filter`): nada con secretos ni con datos de la persona.
  - Con un modelo remoto, la memoria no se lee ni se escribe salvo
    `share_memory_with_remote` en `vasak.conf`. Se decide en cada pedido con
    el modelo efectivo, así que un `:cloud` que Ollama elige por omisión
    también cuenta como remoto.
- **`daemon/keyring`** — busca y guarda por un mapa de atributos y suma el
  borrado de ítems. La clave del proveedor y la llave de la memoria se buscan y
  se crean con el mismo mapa, con `xdg:schema=ar.net.vasak.os.Assistant`
  (protegido por vasak-keyring#55) y `purpose`. No hay migración: un ítem sin
  el esquema no se cuenta ni se usa.
- **`daemon/service`** — puerta de AppArmor (#7): un llamador confinado recibe
  `AccessDenied` en `SetMemoryEnabled`, `ClearMemory`, `SetProviderKey` y
  `HasProviderKey`, y chatea sin memoria. `protocol` suma
  `Error::AccessDenied`.
  Una etiqueta vacía cuenta como confinada. Límite: la puerta mira sólo a
  quien llama, y el perfil `vasak-appimage` todavía deja lanzar un proceso sin
  confinar que la pasa (se cierra en Vasak-OS/vasak-desktop-settings#13).
- **`daemon/memory`, endurecimiento** — no se abre una base sin cifrar ni con
  restos de una migración de Grafeo; las notas se filtran contra inyección
  (NFKC, caracteres de formato, marcadores de rol, comillas, credenciales) y
  van escapadas entre delimitadores con nonce; la ventana de extracción
  descarta mensajes con secretos o datos y el mensaje de la persona tiene
  prioridad en el presupuesto; una época descarta lo extraído si la memoria
  se encendió, apagó o borró en el medio, y no se aprende de lo anterior al
  último encendido.
- El binario se compila con `lto = "fat"` y `codegen-units = 1`.
- **`packaging`** — la unidad tiene `StateDirectory=vasak-assistant` (modo
  0700), `UMask=0077` y `MemoryMax=512M`.

## vasak-assistant 0.2.1

Un modelo «cloud» de Ollama se trata como remoto (#14).

- **`daemon`** — un modelo de Ollama con sufijo `:cloud` o `-cloud` corre en
  ollama.com aunque se le hable al Ollama local, así que la conversación sale de
  la máquina. Ahora cuenta como remoto y necesita `allow_remote`; no se le exige
  https ni al loopback, que el salto a la nube lo cifra Ollama. Vale también para
  el modelo elegido por omisión cuando resulta ser uno `cloud`: sin
  `allow_remote` no se usa, y el estado lo muestra como remoto.

## vasak-assistant 0.2.0

La clave del proveedor se guarda por el servicio, para la pantalla «Asistente»
de Configuración (fase 3 de #1).

- **`protocol`** — dos métodos nuevos en el proxy: `SetProviderKey(url, key)` y
  `HasProviderKey(url)`.
- **`daemon`** — `SetProviderKey` valida la dirección (`normalize_url`, la misma
  forma con la que después se busca la clave; un remoto sólo por https) y la
  clave, y la guarda en el llavero con `CreateItem`, reemplazando la anterior.
  Con el llavero bloqueado contesta `Unavailable` y no abre ningún diálogo.
  `HasProviderKey` dice si hay una clave utilizable para esa dirección (con más
  de una, `false`, igual que la lectura). La clave nunca va al registro ni a un
  mensaje de error.

## vasak-assistant 0.1.0

Primera versión: el servicio y el contrato (fase 1 de #1), con parte de la
fase 2. Conversación con un modelo —local por omisión, o un proveedor remoto si
la persona lo permite— sin ninguna capacidad sobre datos del usuario.

- **`protocol`** — el contrato D-Bus (`ar.net.vasak.os.Assistant`): las
  direcciones del bus, los tipos que viajan (`Message`, `Role`, `ModelInfo`,
  `ServiceStatus`, `Capability`), los proveedores, los dominios, los límites,
  los errores con nombre propio (`ar.net.vasak.os.Assistant.Error.*`) y el
  proxy `Assistant`.
- **`daemon`** — el servicio:
  - El motor de conversación (`conversations`): historial en memoria por
    conversación, con topes de tamaño de mensaje, de cantidad de conversaciones
    y de historial.
  - La interfaz común de los backends de modelo (`backend`) y dos backends:
    Ollama (`ollama`) y uno genérico compatible con la API de OpenAI
    (`openai`). Lo común de HTTP (`http`): tiempos máximos, tope de tamaño de
    respuesta, sin redirecciones y sin proxy; https con rustls.
  - La configuración (`config`), en la sección `assistant` de `vasak.conf`:
    backend, dirección, modelo y `allow_remote`. Local o remoto sale de la
    dirección; un remoto exige permiso explícito, https y modelo.
  - La clave del proveedor (`keyring`), leída de `vasak-keyring` por la API del
    Secret Service y atada a la dirección del backend. Nunca en disco, en el
    entorno ni en el registro.
  - La interfaz D-Bus (`service`): `Status` (con `model.local` y
    `model.host` para el indicador de «esto sale de la caja»), `Capabilities`
    (las de datos del usuario, no disponibles; `remote_backends` según
    `allow_remote`), `Models`, `NewConversation`, `Conversations`,
    `History`, `Chat` y `DeleteConversation`.
- **`packaging`** — la unidad de usuario de systemd y la activación por D-Bus.
