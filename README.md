# JKHostMC

App de escritorio (Rust + Tauri 2) para crear y hostear servidores de Minecraft desde tu PC.

## Uso

1. Abre **JKHostMC** desde el menú Inicio.
2. **+ Nuevo servidor** → elige el tipo (Vanilla, Paper, Fabric, Forge o NeoForge), la versión y la RAM.
3. Acepta el EULA de Minecraft y pulsa **Iniciar**.
4. En **Conectar amigos** tienes la dirección que debes pasarles.

Si cierras la ventana con servidores encendidos, la app primero guarda los mundos y luego se cierra sola.

Los servidores se guardan en `%USERPROFILE%\JKHostMC` (cada uno en su carpeta, junto con el Java que se descarga automáticamente).
Para usar otra carpeta, define la variable `JKHOSTMC_DATA`.

## Manual de usuario

El manual completo, paso a paso y con capturas, está en [docs/Manual de JKHostMC.pdf](docs/Manual%20de%20JKHostMC.pdf).

Su fuente está en `docs/manual/`. Para regenerarlo:

1. Con la app de prueba abierta (servidores de ejemplo, sin tocar los reales), `node docs/manual/shots.mjs docs/manual/img docs/manual/capturas.json` saca las capturas con Edge sin ventana.
2. `node docs/manual/topdf.mjs "<ruta completa>/docs/manual/manual.html" "docs/Manual de JKHostMC.pdf"` imprime el PDF.

## Qué hace

- Lista de versiones en vivo desde Mojang, PaperMC, FabricMC, Forge y NeoForge.
- Descarga el Java correcto para cada versión (8, 17, 21 o 25, Eclipse Temurin).
- Ejecuta los instaladores de Forge y NeoForge, y lee su `run.bat` para saber cómo arrancar el servidor.
- Consola en vivo con comandos, jugadores conectados y botones de OP y expulsar.
- Rendimiento: gráficas de RAM y CPU de los últimos 10 minutos y botón «Medir lag» (TPS y ms por tick).
- Vuelve a arrancar el servidor solo si se cae (hasta 3 veces en 10 minutos), salvo cuando fallaría igual.
- Diagnóstico de caídas: lee el informe de cierre y la consola, dice en español qué pasó y qué mod parece el culpable (mods que faltan, mods solo de cliente, Java equivocado, falta de RAM, puerto ocupado…), con botón para desactivar ese mod.
- Editor de la configuración de mods y plugins (carpeta config), comprueba JSON y TOML antes de guardar y hace una copia de cada versión.
- Paquetes de datos (datapacks) de Modrinth o en .zip (también si vienen dentro de una carpeta) para el mundo activo, que se pueden desactivar sin borrarlos, con «Aplicar ahora» (minecraft:reload, que no recarga los plugins de Paper).
- Paquete de recursos del servidor: de Modrinth o con un enlace propio (JKHostMC comprueba el .zip y calcula su huella SHA-1), obligatorio o no y con mensaje.
- Historial del chat, de quién entra y sale (con lo que duró cada sesión), muertes y logros, leído de los logs, con búsqueda, filtros por jugador y día, opción de guardarlo como .txt y un resumen semanal por jugador (horas, sesiones, mensajes, muertes, logros, última vez).
- Alertas de rendimiento: avisa si hay lag, el procesador va al límite o el PC se queda sin memoria, y propone arreglos (bajar distancias, pregenerar, reiniciar).
- Modpacks de Modrinth (.mrpack): crea un servidor desde un modpack o un archivo, y exporta un «pack para tus amigos» con los mods que necesitan.
- Avisa de actualizaciones de mods y plugins de Modrinth y las instala comprobando su huella.
- Icono en la bandeja del sistema: cerrar la ventana no apaga los servidores. Opción de abrirse con Windows y de encender servidores al abrir.
- Mundos: varios por servidor, crear uno nuevo con semilla y tipo, importar un .zip o una partida de un jugador, y cambiar de uno a otro.
- Reglas del juego en español (conservar inventario, ciclo día/noche, creepers…), al momento o al encender.
- Estadísticas de cada jugador: tiempo jugado, última conexión, muertes, recorrido y bloques picados.
- Pregenerar el mapa con Chunky, con barra de progreso.
- Cambiar a una versión más nueva de Minecraft: copia del mundo, comprueba los mods en Modrinth, actualiza los compatibles y aparta los demás; lo mismo con los paquetes de datos, y cambia el paquete de recursos a su versión nueva.
- Duplicar un servidor entero para hacer pruebas.
- Control desde el móvil en la misma Wi-Fi, con contraseña (lo que toca el PC queda bloqueado desde fuera).
- Túnel con playit.gg para jugar sin abrir puertos (descarga el programa oficial y comprueba su huella SHA-256).
- Registros: visor de logs (también los comprimidos e informes de cierre) con búsqueda, log propio de JKHostMC y aviso de problemas (copias o reinicios fallidos, cierres inesperados).
- Reinicios programados a horas fijas, con cuenta atrás en el chat del juego y botón para cancelar.
- Jugadores: lista blanca, operadores, baneos y expulsar, con el servidor encendido o apagado.
- Copias de seguridad del mundo: automáticas al detener y cada X horas encendido (sin cortar la partida), manuales, y restaurar con un clic.
- Buscador de Modrinth: instala mods (Fabric, Forge, NeoForge) o plugins (Paper) compatibles con un clic, dependencias incluidas.
- Editor de `server.properties`, RAM, subida de mods y plugins arrastrando archivos.
- IP local y pública, apertura del puerto por UPnP y ayuda para casos con CGNAT (Playit.gg, Tailscale, Radmin VPN).
- Si la app se cierra de golpe, los procesos de Java se cierran con ella (Job Object de Windows).

## Cómo está hecha

El núcleo en Rust levanta un pequeño servidor web interno (axum) que solo escucha en `127.0.0.1`.
La ventana de Tauri muestra la interfaz (`web/index.html`), que habla con ese servidor.

| Archivo | Contenido |
|---|---|
| `src-tauri/src/main.rs` | Ventana de Tauri, API interna y cierre seguro |
| `src-tauri/src/install.rs` | Versiones de cada loader e instalación |
| `src-tauri/src/runtime.rs` | Proceso de Java, consola, inicio y parada |
| `src-tauri/src/java.rs` | Descarga automática de Java |
| `src-tauri/src/net.rs` | IPs y UPnP |
| `src-tauri/src/logs.rs` | Registros y avisos de problemas |
| `src-tauri/src/perf.rs` | Uso de RAM y CPU, medición de TPS |
| `src-tauri/src/mrpack.rs` | Modpacks .mrpack y pack para amigos |
| `src-tauri/src/settings.rs` | Preferencias generales e inicio con Windows |
| `src-tauri/src/tunnel.rs` | Túnel con playit.gg |
| `src-tauri/src/worlds.rs` | Mundos, importar y duplicar |
| `src-tauri/src/gamerules.rs` | Reglas del juego |
| `src-tauri/src/stats.rs` | Estadísticas de jugadores |
| `src-tauri/src/pregen.rs` | Pregenerar el mapa con Chunky |
| `src-tauri/src/upgrade.rs` | Cambio de versión de Minecraft |
| `src-tauri/src/remote.rs` | Acceso desde el móvil con contraseña |
| `src-tauri/src/packs.rs` | Paquetes de datos y de recursos |
| `src-tauri/src/history.rs` | Historial del chat y conexiones |
| `src-tauri/src/diagnose.rs` | Diagnóstico de caídas y mod culpable |
| `src-tauri/src/configs.rs` | Editor de configuración de mods con copias |
| `src-tauri/src/restart.rs` | Reinicios programados |
| `src-tauri/src/players.rs` | Lista blanca, operadores y baneos |
| `src-tauri/src/backup.rs` | Copias de seguridad del mundo |
| `src-tauri/src/modrinth.rs` | Buscador e instalación desde Modrinth |
| `src-tauri/src/props.rs` | Lectura y escritura de `server.properties` |
| `web/index.html` | Interfaz |
| `web/fonts/` | Pixelify Sans (licencia SIL OFL 1.1), la letra pixelada de la interfaz |
| `tools/make-icon.mjs` | Dibuja el icono (`npm run icon` genera todos los tamaños) |

## Compilar

```powershell
npm install
npx tauri build
```

El instalador queda en `C:\Users\USUARIO\.cache\jkhostmc-target\release\bundle\nsis\` (la compilación se hace fuera de OneDrive).

Para probar sin tocar tus servidores: `JKHOSTMC_DATA` apunta a otra carpeta y `JKHOSTMC_MONITOR=1` abre la ventana en el segundo monitor.
