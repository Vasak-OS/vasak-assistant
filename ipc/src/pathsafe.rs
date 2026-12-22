//! Abrir archivos de configuración y estado sin seguir symlinks en los
//! componentes de la ruta.
//!
//! Una aplicación confinada que comparte el `uid` de la persona (una AppImage,
//! por ejemplo) puede plantar un symlink un nivel por encima de los archivos del
//! servicio —renombrar `~/.config` y dejarlo apuntando a un directorio suyo— para
//! que, al próximo arranque, el servicio lea su `vasak.conf` (con `allow_remote`
//! y una URL propias) en vez del de la persona. El perfil AppArmor no puede
//! cerrar ese hueco sin negar escribir directorios que las apps legítimas usan;
//! el cierre es del lado del servicio (#51).
//!
//! Como el atacante corre con el mismo `uid`, comprobar el dueño no alcanza por
//! sí solo: la defensa es **no seguir ningún symlink** en la ruta. Se abre cada
//! componente con `openat(O_NOFOLLOW)` a partir del descriptor del componente
//! anterior, de modo que un symlink plantado hace fallar `openat` (`ELOOP`, o
//! `ENOTDIR` en un componente intermedio abierto con `O_DIRECTORY`) en vez de
//! redirigir la lectura. La raíz de confianza (`base`: el home, que el atacante
//! no puede renombrar porque no escribe en `/home`) sí se abre siguiendo
//! symlinks; sólo se verifican los componentes *por debajo* de ella.

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

/// Los componentes normales de una ruta relativa (sin `..`, `.`, raíz ni
/// prefijo). Un `..` podría escapar del árbol de confianza; `.` no aporta y
/// confunde el recorrido. Una ruta vacía también es un error.
fn normal_components(relative: &Path) -> io::Result<Vec<&OsStr>> {
    let mut out = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => out.push(name),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "la ruta relativa sólo puede tener nombres normales",
                ))
            }
        }
    }
    if out.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "la ruta relativa está vacía",
        ));
    }
    Ok(out)
}

fn to_cstring(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "el nombre tiene un byte nulo"))
}

/// Abre `base` como directorio, siguiendo symlinks: es la raíz de confianza.
fn open_base_dir(base: &Path) -> io::Result<OwnedFd> {
    let path = CString::new(base.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "la ruta base tiene un byte nulo",
        )
    })?;
    // SAFETY: `path` apunta a una cadena C válida con terminador nulo.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` es un descriptor recién abierto y válido; tomamos su propiedad.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Abre un componente intermedio como directorio sin seguir symlinks: si es un
/// symlink, `openat` falla sin seguirlo (en Linux, con `O_DIRECTORY`, suele ser
/// `ENOTDIR`, no `ELOOP`).
fn open_dir_component(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    let c = to_cstring(name)?;
    // SAFETY: `parent` es un fd de directorio válido; `c` es una cadena C válida.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` es un descriptor recién abierto y válido; tomamos su propiedad.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Como [`open_dir_component`], pero un componente que todavía no existe
/// (`ENOENT`) no es un error: devuelve `None`. Un symlink sigue fallando
/// (`ENOTDIR`/`ELOOP`), igual que cualquier otro error.
fn open_dir_component_opt(parent: &OwnedFd, name: &OsStr) -> io::Result<Option<OwnedFd>> {
    match open_dir_component(parent, name) {
        Ok(fd) => Ok(Some(fd)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Abre el fd de directorio del que cuelga el último componente de `relative`,
/// recorriendo los intermedios sin seguir symlinks.
fn walk_to_parent<'a>(base: &Path, relative: &'a Path) -> io::Result<(OwnedFd, &'a OsStr)> {
    let components = normal_components(relative)?;
    let (last, dirs) = components.split_last().expect("hay al menos un componente");
    let mut dir = open_base_dir(base)?;
    for name in dirs {
        dir = open_dir_component(&dir, name)?;
    }
    Ok((dir, last))
}

/// Abre `base`/`relative` para lectura rechazando que cualquier componente de
/// `relative` sea un symlink. `base` es la raíz de confianza (se sigue). El
/// archivo final tiene que ser un archivo común del `uid` efectivo. Se abre con
/// `O_NONBLOCK` para que un FIFO plantado en el último componente no deje el
/// `openat` esperando a un escritor: con la bandera vuelve en el acto y el
/// chequeo de archivo común lo rechaza. En un archivo común `O_NONBLOCK` no
/// cambia la lectura.
pub fn open_read_beneath(base: &Path, relative: &Path) -> io::Result<File> {
    let (dir, file_name) = walk_to_parent(base, relative)?;
    let c = to_cstring(file_name)?;
    // SAFETY: `dir` es un fd de directorio válido; `c` es una cadena C válida.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` es un descriptor recién abierto y válido; tomamos su propiedad.
    let file = unsafe { File::from_raw_fd(fd) };

    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no es un archivo común",
        ));
    }
    // SAFETY: `geteuid` no tiene precondiciones y no falla.
    let euid = unsafe { libc::geteuid() };
    if metadata.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "el archivo no es del usuario",
        ));
    }
    Ok(file)
}

/// Verifica que ningún componente de `relative` bajo `base` sea un symlink, sin
/// abrir el último para lectura: para cuando otra biblioteca abre la ruta por su
/// cuenta (la base de la memoria la abre Grafeo). Recorre los directorios
/// intermedios que existen con `O_NOFOLLOW` y mira el último con
/// `fstatat(AT_SYMLINK_NOFOLLOW)`. Que un intermedio o el último todavía no
/// existan es válido —se crearán bajo el árbol ya verificado— y no se confunde
/// con un symlink: sólo un componente que SÍ existe y es symlink, o cualquier
/// otro error, hace fallar.
pub fn verify_tree_beneath(base: &Path, relative: &Path) -> io::Result<()> {
    let components = normal_components(relative)?;
    let (last, dirs) = components.split_last().expect("hay al menos un componente");
    let mut dir = open_base_dir(base)?;
    for name in dirs {
        match open_dir_component_opt(&dir, name)? {
            Some(next) => dir = next,
            // Falta un intermedio: lo que cuelga de él tampoco existe, así que no
            // hay symlink que seguir; se creará bajo el prefijo ya verificado.
            None => return Ok(()),
        }
    }
    let c = to_cstring(last)?;
    // SAFETY: `stat` es un buffer del tipo correcto que `fstatat` rellena.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` es un fd de directorio válido; `c` es una cadena C válida;
    // `stat` apunta a memoria propia del tamaño correcto.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(error);
    }
    if (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "el último componente es un symlink",
        ));
    }
    Ok(())
}

/// Escribe `content` en `base`/`relative` de forma **atómica** (un temporal en la
/// misma carpeta y luego `rename`) y **sin seguir symlinks** en los componentes
/// de `relative`. `base` es la raíz de confianza (se sigue), igual que en
/// [`open_read_beneath`]; los directorios intermedios se abren con `O_NOFOLLOW` y
/// el temporal se crea con `O_EXCL | O_NOFOLLOW`, así un symlink plantado por una
/// app confinada no redirige la escritura (#51). El `rename` se hace dentro del
/// mismo descriptor de directorio ya verificado, de modo que no vuelve a resolver
/// la ruta. La carpeta que contiene el archivo final tiene que existir.
pub fn write_beneath(base: &Path, relative: &Path, content: &[u8]) -> io::Result<()> {
    let (dir, file_name) = walk_to_parent(base, relative)?;
    write_in_dir(&dir, file_name, content)
}

/// Crea un temporal en `dir` (sin seguir symlinks y fallando si el nombre ya
/// existe), escribe `content`, lo sincroniza y lo mueve al nombre final con un
/// `rename` atómico dentro del mismo directorio. Ante cualquier error borra el
/// temporal para no dejar basura.
fn write_in_dir(dir: &OwnedFd, file_name: &OsStr, content: &[u8]) -> io::Result<()> {
    let final_name = to_cstring(file_name)?;
    let tmp_name = temp_name(file_name);
    let tmp = to_cstring(&tmp_name)?;
    // `O_EXCL | O_NOFOLLOW`: si alguien plantó ese nombre (symlink o no), falla en
    // vez de escribir donde apunta. Modo `0600` (la carpeta de estado ya es 0700).
    // SAFETY: `dir` es un fd de directorio válido; `tmp` es una cadena C válida.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` es un descriptor recién abierto y válido; tomamos su propiedad.
    let mut file = unsafe { File::from_raw_fd(fd) };
    // Sincronizar antes del `rename`: un corte no deja el archivo final a medias.
    if let Err(error) = file.write_all(content).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = unlink_in_dir(dir, &tmp);
        return Err(error);
    }
    drop(file);
    // SAFETY: `dir` es un fd de directorio válido; `tmp` y `final_name` son
    // cadenas C válidas.
    let rc = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            dir.as_raw_fd(),
            final_name.as_ptr(),
        )
    };
    if rc < 0 {
        let error = io::Error::last_os_error();
        let _ = unlink_in_dir(dir, &tmp);
        return Err(error);
    }
    Ok(())
}

/// Borra `name` dentro de `dir` (para limpiar el temporal).
fn unlink_in_dir(dir: &OwnedFd, name: &CString) -> io::Result<()> {
    // SAFETY: `dir` es un fd de directorio válido; `name` es una cadena C válida.
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Crea `base`/`relative` como directorio —y los intermedios que falten— **sin
/// seguir symlinks** en ningún componente de `relative`, en modo `0700`. `base`
/// es la raíz de confianza (se sigue), igual que en [`open_read_beneath`] y
/// [`write_beneath`]. Cada componente se crea con `mkdirat` y se reabre con
/// `O_NOFOLLOW | O_DIRECTORY`: uno que ya exista como symlink hace fallar
/// (`ENOTDIR`/`ELOOP`) en vez de seguirlo; uno que ya exista como directorio
/// común se reutiliza. Cierra, del lado de la creación de la carpeta de estado,
/// el mismo hueco que la lectura y la escritura ya cubren (#51).
pub fn create_dir_beneath(base: &Path, relative: &Path) -> io::Result<()> {
    let components = normal_components(relative)?;
    let mut dir = open_base_dir(base)?;
    for name in components {
        dir = make_or_open_dir_component(&dir, name)?;
    }
    Ok(())
}

/// Crea `name` como subdirectorio de `parent` en modo `0700` y lo abre sin seguir
/// symlinks; si ya existe, abre lo que haya (un symlink lo rechaza el `openat`
/// con `O_NOFOLLOW`). Una carrera entre el `mkdirat` y el `openat` queda cubierta:
/// se abre el componente resultante, que si es un symlink igual se rechaza.
fn make_or_open_dir_component(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    let c = to_cstring(name)?;
    // SAFETY: `parent` es un fd de directorio válido; `c` es una cadena C válida.
    let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o700) };
    if rc < 0 {
        let error = io::Error::last_os_error();
        // `EEXIST` no es error: ya está; se abre lo que haya (un symlink falla).
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    open_dir_component(parent, name)
}

/// Un nombre temporal en la misma carpeta que el archivo final: un punto
/// inicial, el nombre, y un sufijo con el pid y el instante para no chocar con
/// otra escritura en curso.
fn temp_name(file_name: &OsStr) -> OsString {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let mut name = OsString::from(".");
    name.push(file_name);
    name.push(format!(".tmp.{}.{nanos}", std::process::id()));
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("vasak-pathsafe-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read(mut file: File) -> String {
        let mut s = String::new();
        file.read_to_string(&mut s).unwrap();
        s
    }

    #[test]
    fn un_archivo_comun_se_abre_y_se_lee() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("a/b")).unwrap();
        std::fs::write(t.0.join("a/b/c.conf"), "hola").unwrap();
        let file = open_read_beneath(&t.0, Path::new("a/b/c.conf")).unwrap();
        assert_eq!(read(file), "hola");
    }

    #[test]
    fn la_base_si_se_sigue_aunque_sea_un_symlink() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("real")).unwrap();
        std::fs::write(t.0.join("real/x"), "ok").unwrap();
        symlink(t.0.join("real"), t.0.join("home")).unwrap();
        let file = open_read_beneath(&t.0.join("home"), Path::new("x")).unwrap();
        assert_eq!(read(file), "ok");
    }

    #[test]
    fn un_componente_intermedio_symlink_se_rechaza() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("atacante/vasak")).unwrap();
        std::fs::write(t.0.join("atacante/vasak/vasak.conf"), "malo").unwrap();
        std::fs::create_dir_all(t.0.join("home")).unwrap();
        symlink(t.0.join("atacante"), t.0.join("home/.config")).unwrap();
        // Con `O_DIRECTORY | O_NOFOLLOW` Linux da `ENOTDIR` (no `ELOOP`) para un
        // symlink intermedio. Se acepta cualquiera de los dos para no atarse al
        // kernel, pero se comprueba que falle por no seguir el symlink, no por
        // otra causa (permisos, ruta mal formada).
        let error = open_read_beneath(&t.0.join("home"), Path::new(".config/vasak/vasak.conf"))
            .unwrap_err();
        assert!(matches!(
            error.raw_os_error(),
            Some(libc::ENOTDIR | libc::ELOOP)
        ));
    }

    #[test]
    fn un_archivo_alcanzable_solo_por_un_directorio_symlink_no_se_lee() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("afuera")).unwrap();
        std::fs::write(t.0.join("afuera/secreto"), "no").unwrap();
        std::fs::create_dir_all(t.0.join("home")).unwrap();
        symlink(t.0.join("afuera"), t.0.join("home/dir")).unwrap();
        assert!(open_read_beneath(&t.0.join("home"), Path::new("dir/secreto")).is_err());
    }

    #[test]
    fn el_archivo_final_symlink_se_rechaza() {
        let t = Tmp::new();
        std::fs::write(t.0.join("real"), "x").unwrap();
        symlink(t.0.join("real"), t.0.join("enlace")).unwrap();
        let error = open_read_beneath(&t.0, Path::new("enlace")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    #[test]
    fn un_directorio_como_archivo_final_se_rechaza() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("d")).unwrap();
        assert!(open_read_beneath(&t.0, Path::new("d")).is_err());
    }

    #[test]
    fn las_rutas_con_punto_punto_punto_o_vacias_se_rechazan() {
        let t = Tmp::new();
        std::fs::write(t.0.join("f"), "x").unwrap();
        for bad in ["../f", "a/../f", "./f", "", "/f"] {
            let error = open_read_beneath(&t.0, Path::new(bad)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
            assert!(
                verify_tree_beneath(&t.0, Path::new(bad)).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn verificar_pasa_si_el_ultimo_componente_no_existe_todavia() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("a")).unwrap();
        verify_tree_beneath(&t.0, Path::new("a/nuevo")).unwrap();
    }

    #[test]
    fn verificar_pasa_con_un_ultimo_componente_real() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("a/b")).unwrap();
        verify_tree_beneath(&t.0, Path::new("a/b")).unwrap();
    }

    #[test]
    fn verificar_falla_si_el_ultimo_componente_es_symlink() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("a")).unwrap();
        std::fs::create_dir_all(t.0.join("otro")).unwrap();
        symlink(t.0.join("otro"), t.0.join("a/b")).unwrap();
        assert!(verify_tree_beneath(&t.0, Path::new("a/b")).is_err());
    }

    #[test]
    fn verificar_falla_si_un_intermedio_es_symlink() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("otro/b")).unwrap();
        symlink(t.0.join("otro"), t.0.join("a")).unwrap();
        assert!(verify_tree_beneath(&t.0, Path::new("a/b/c")).is_err());
    }

    #[test]
    fn verificar_pasa_si_un_intermedio_no_existe_todavia() {
        // Primer arranque sin systemd: faltan los directorios intermedios. No hay
        // symlink que seguir, así que la ruta es segura y se creará bajo ella.
        let t = Tmp::new();
        verify_tree_beneath(&t.0, Path::new("falta/vasak-assistant/memory")).unwrap();
    }

    #[test]
    fn un_fifo_en_el_componente_final_se_rechaza_sin_colgar() {
        // Sin `O_NONBLOCK`, abrir un FIFO sin escritor dejaría el `openat`
        // esperando; con la bandera vuelve en el acto y el chequeo de archivo
        // común lo rechaza.
        let t = Tmp::new();
        let fifo = t.0.join("f");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `c` es una cadena C válida; `mkfifo` no tiene otras precondiciones.
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(
            rc,
            0,
            "no se pudo crear el FIFO: {}",
            io::Error::last_os_error()
        );
        assert!(open_read_beneath(&t.0, Path::new("f")).is_err());
    }

    // ── write_beneath ────────────────────────────────────────────────────────

    /// Lo que hay en una carpeta, ordenado: para ver que no queda un temporal.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn escribir_crea_el_archivo_con_su_contenido_y_sin_dejar_temporales() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("estado")).unwrap();
        write_beneath(&t.0, Path::new("estado/provider.json"), b"{\"a\":1}").unwrap();
        assert_eq!(
            std::fs::read_to_string(t.0.join("estado/provider.json")).unwrap(),
            "{\"a\":1}"
        );
        assert_eq!(names(&t.0.join("estado")), ["provider.json"]);
    }

    #[test]
    fn escribir_reemplaza_el_contenido_anterior_entero() {
        let t = Tmp::new();
        std::fs::write(t.0.join("f"), "un contenido anterior bastante más largo").unwrap();
        write_beneath(&t.0, Path::new("f"), b"corto").unwrap();
        assert_eq!(std::fs::read_to_string(t.0.join("f")).unwrap(), "corto");
        assert_eq!(names(&t.0), ["f"]);
    }

    #[test]
    fn el_archivo_escrito_es_privado_del_usuario() {
        let t = Tmp::new();
        write_beneath(&t.0, Path::new("f"), b"x").unwrap();
        let mode = std::fs::metadata(t.0.join("f")).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn un_lector_concurrente_ve_el_contenido_viejo_o_el_nuevo_nunca_a_medias() {
        let t = Tmp::new();
        let viejo = "a".repeat(256 * 1024);
        let nuevo = "b".repeat(256 * 1024);
        std::fs::write(t.0.join("f"), &viejo).unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (dir, viejo, nuevo, done) =
                (t.0.clone(), viejo.clone(), nuevo.clone(), done.clone());
            std::thread::spawn(move || {
                for round in 0..200 {
                    let content = if round % 2 == 0 { &nuevo } else { &viejo };
                    write_beneath(&dir, Path::new("f"), content.as_bytes()).unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let mut reads = 0;
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            let seen = std::fs::read_to_string(t.0.join("f")).unwrap();
            assert!(
                seen == viejo || seen == nuevo,
                "contenido a medias: {} bytes",
                seen.len()
            );
            reads += 1;
        }
        writer.join().unwrap();
        assert!(reads > 0);
    }

    #[test]
    fn escribir_no_sigue_un_directorio_intermedio_symlink() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("atacante")).unwrap();
        std::fs::create_dir_all(t.0.join("home")).unwrap();
        symlink(t.0.join("atacante"), t.0.join("home/estado")).unwrap();
        let error =
            write_beneath(&t.0.join("home"), Path::new("estado/provider.json"), b"x").unwrap_err();
        assert!(matches!(
            error.raw_os_error(),
            Some(libc::ENOTDIR | libc::ELOOP)
        ));
        assert!(names(&t.0.join("atacante")).is_empty());
    }

    #[test]
    fn un_archivo_final_symlink_se_reemplaza_sin_escribir_donde_apunta() {
        let t = Tmp::new();
        std::fs::write(t.0.join("secreto"), "intacto").unwrap();
        symlink(t.0.join("secreto"), t.0.join("provider.json")).unwrap();
        write_beneath(&t.0, Path::new("provider.json"), b"nuevo").unwrap();
        assert_eq!(
            std::fs::read_to_string(t.0.join("secreto")).unwrap(),
            "intacto"
        );
        let meta = std::fs::symlink_metadata(t.0.join("provider.json")).unwrap();
        assert!(meta.file_type().is_file(), "el symlink quedó en pie");
        assert_eq!(
            std::fs::read_to_string(t.0.join("provider.json")).unwrap(),
            "nuevo"
        );
    }

    #[test]
    fn la_base_de_escritura_si_se_sigue_aunque_sea_un_symlink() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("real")).unwrap();
        symlink(t.0.join("real"), t.0.join("home")).unwrap();
        write_beneath(&t.0.join("home"), Path::new("f"), b"ok").unwrap();
        assert_eq!(std::fs::read_to_string(t.0.join("real/f")).unwrap(), "ok");
    }

    #[test]
    fn escribir_rechaza_rutas_con_punto_punto_o_vacias() {
        let t = Tmp::new();
        for bad in ["../f", "a/../f", "./f", "", "/f"] {
            let error = write_beneath(&t.0, Path::new(bad), b"x").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        assert!(names(&t.0).is_empty());
    }

    #[test]
    fn escribir_en_una_carpeta_que_no_existe_falla_sin_crearla() {
        let t = Tmp::new();
        assert!(write_beneath(&t.0, Path::new("falta/f"), b"x").is_err());
        assert!(names(&t.0).is_empty());
    }

    #[test]
    fn si_el_rename_falla_no_queda_el_temporal() {
        // El nombre final es una carpeta con contenido: el `rename` no puede.
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("f/dentro")).unwrap();
        assert!(write_beneath(&t.0, Path::new("f"), b"x").is_err());
        assert_eq!(names(&t.0), ["f"]);
    }

    #[test]
    fn crear_carpetas_crea_los_intermedios_en_modo_0700_y_reutiliza_las_que_hay() {
        let t = Tmp::new();
        create_dir_beneath(&t.0, Path::new("a/b/c")).unwrap();
        create_dir_beneath(&t.0, Path::new("a/b/c")).unwrap();
        for dir in ["a", "a/b", "a/b/c"] {
            let meta = std::fs::metadata(t.0.join(dir)).unwrap();
            assert!(meta.is_dir(), "{dir}");
            assert_eq!(meta.mode() & 0o777, 0o700, "{dir}");
        }
    }

    #[test]
    fn crear_carpetas_no_sigue_un_symlink_ni_crea_en_su_destino() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.0.join("atacante")).unwrap();
        std::fs::create_dir_all(t.0.join("home")).unwrap();
        symlink(t.0.join("atacante"), t.0.join("home/estado")).unwrap();
        let error = create_dir_beneath(&t.0.join("home"), Path::new("estado/vasak")).unwrap_err();
        assert!(matches!(
            error.raw_os_error(),
            Some(libc::ENOTDIR | libc::ELOOP)
        ));
        assert!(names(&t.0.join("atacante")).is_empty());
    }

    #[test]
    fn crear_carpetas_rechaza_rutas_con_punto_punto_o_vacias() {
        let t = Tmp::new();
        for bad in ["../f", "a/../f", "./f", "", "/f"] {
            let error = create_dir_beneath(&t.0, Path::new(bad)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        assert!(names(&t.0).is_empty());
    }

    #[test]
    fn crear_carpetas_donde_hay_un_archivo_comun_falla() {
        let t = Tmp::new();
        std::fs::write(t.0.join("f"), "x").unwrap();
        assert!(create_dir_beneath(&t.0, Path::new("f/sub")).is_err());
    }

    // Sin prueba: "el archivo es de otro uid" (`PermissionDenied`). Hace falta
    // otro uid real para crearlo; un `chown` no se puede sin privilegios.
}
