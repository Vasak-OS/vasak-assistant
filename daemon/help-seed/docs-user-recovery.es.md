---
title: Recuperar desde el medio en vivo
source: https://os.vasak.net.ar/docs/user/recovery/
---

Cuando VasakOS ya no arranca, vuelve a una instantánea anterior desde el USB de instalación, también en discos cifrados.

> **¿El sistema todavía arranca?** Entonces no necesitas esto. Volver a una instantánea
> desde el escritorio en marcha está en [Actualizar y volver atrás](/docs/user/updating/).
> Esta guía es para cuando **ya nada arranca** y la única vía es el USB de instalación.

VasakOS guarda instantáneas automáticas de tu sistema antes de cada actualización. Si una
actualización deja el equipo sin arrancar, puedes volver a la instantánea anterior desde el
medio en vivo con una sola herramienta guiada, sin escribir comandos a mano.

## Qué vas a necesitar

- El USB de instalación de VasakOS (el mismo con el que instalaste).
- Si tu disco está cifrado, la **frase de cifrado**. La recuperación la pide y sin ella no
  puede abrir el disco.

## Paso a paso

1. **Arranca desde el USB de instalación.** Conecta el USB y enciende el equipo eligiendo
   arrancar desde él (suele ser F12, F2 o Supr al prender, según la placa).

2. **Abre una terminal** en el medio en vivo.

3. **Ejecuta la recuperación:**

   ```bash
   sudo vasak-recuperar
   ```

4. **Responde las preguntas.** La herramienta hace sola lo que antes había que hacer a mano:

   - **Encuentra tu instalación** en los discos y te la muestra para que la elijas. Si tienes
     más de un disco, eliges cuál recuperar.
   - **Si el disco está cifrado**, te pide la frase de cifrado y lo abre. Las instalaciones
     cifradas (LUKS) están cubiertas: no hace falta nada extra.
   - **Lista las instantáneas guardadas**, con su fecha, para que elijas a cuál volver.
     Normalmente es la última de antes de que el problema apareciera.
   - **Vuelve a esa instantánea** después de que lo confirmes.
   - **Deja el arranque entero**: restaura el kernel y rehace el menú de arranque. Este
     último paso es el que evita el peor final —un sistema que arranca pero sin red ni
     gráficos—, y por eso la herramienta lo hace por ti.

5. **Reinicia y quita el USB.** El equipo arranca en la instantánea que elegiste, como
   estaba antes de la actualización que lo rompió.

## Lo que no se pierde

Volver a una instantánea no borra tus datos: una instantánea es un punto al que volver, y el
estado actual queda guardado como una instantánea más. Si te equivocaste de instantánea,
puedes correr la recuperación otra vez y elegir otra.

Si algo falla a mitad de camino, la herramienta desmonta todo y cierra el disco cifrado
antes de salir: no deja el sistema a medio tocar.

## Si la recuperación no encuentra la instalación

Puede pasar en discos con una disposición poco común. En ese caso queda el camino manual,
paso por paso, en la documentación del repositorio de `vasak-desktop-settings`
(`docs/volver-atras.md`, sección «Si nada arranca»). Si llegaste hasta ahí, también es un
buen momento para [reportar el problema](/docs/user/report-bugs/): la autodetección debería
haber funcionado.
