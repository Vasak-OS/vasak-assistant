---
title: Vasak Store no carga: error IncludePath de pacman
source: https://os.vasak.net.ar/docs/user/store-repository-error/
---

Soluciona el error IncludePath de pacman que deja Vasak Store vacía: desactiva el repositorio mal configurado y comprueba las actualizaciones.

Si **Vasak Store no carga absolutamente nada**, se ve vacía o no muestra aplicaciones, y al
usar pacman aparece el siguiente error, esta guía te muestra cómo recuperarla:

```text
error: config file IncludePath could not be read: No such file or directory
```

En este caso, un **repositorio mal configurado** apunta mediante `Include` a una lista de
réplicas que no existe. Pacman no puede leer esa configuración y la tienda deja de cargar.
En las capturas, el repositorio aparece como `repo-name` y muestra los valores de ejemplo
`ServerName` e `IncludePath`; en tu equipo el nombre y la ruta pueden ser diferentes.

![Terminal con el error de pacman que indica que no puede leer IncludePath porque el archivo no existe](https://i.postimg.cc/FzSYFwdc/01-error-pacman.jpg)

## 1. Abre la sección Repositorios

Abre **Vasak Store** y selecciona **Repositorios** en la barra superior.

![Vasak Store con la pestaña Repositorios marcada en la barra superior](https://i.postimg.cc/909DXsRL/02-abrir-repositorios.jpg)

## 2. Desactiva el repositorio mal configurado

Busca el repositorio que contiene la ruta `Include` incorrecta. En este ejemplo es
`repo-name`. Apaga su interruptor para desactivarlo y escribe tu contraseña cuando el
sistema te la pida para autorizar el cambio. Tiene que quedar como **Inactivo**.

Desactiva únicamente el repositorio relacionado con el error. **No se desinstala ningún
paquete ni aplicación**: el repositorio sólo deja de ofrecer sus paquetes y actualizaciones.

![Repositorio repo-name desactivado en Vasak Store, con sus datos ServerName e IncludePath](https://i.postimg.cc/1XF8RbnW/03-desactivar-repositorio.jpg)

### Si el repositorio no aparece en la lista

Las versiones actuales de Vasak Store pueden ocultar entradas con valores de ejemplo como
`ServerName` e `IncludePath`. En ese caso, abre `/etc/pacman.conf` como administrador y busca
la sección `[repo-name]`. Comenta ese bloque agregando `#` al comienzo de sus líneas; para
este ejemplo debe quedar así:

```conf
#[repo-name]
#Server = ServerName
#Include = IncludePath
```

Si el bloque contiene más líneas, comenta también las que pertenecen a ese repositorio. No
modifiques otras secciones. Guarda el archivo y continúa con el paso siguiente.

## 3. Comprueba las actualizaciones de nuevo

Entra en **Actualizaciones** y pulsa **Comprobar de nuevo**. Espera a que termine la
comprobación: después de eso, la tienda ya debería volver a mostrar su contenido.

![Sección Actualizaciones de Vasak Store con el botón Comprobar de nuevo marcado](https://i.postimg.cc/SQY2GYT0/04-comprobar-actualizaciones.png)
