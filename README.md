# Midulive

Alternativa nativa a OBS para macOS, escrita en Rust con [GPUI](https://gpui.rs). Emite a varias plataformas a la vez con un único codificado por hardware.

## Qué hace

- **Multistream**: YouTube, Twitch, Kick, Instagram, TikTok, X y cualquier servidor RTMP/RTMPS. El vídeo se codifica una sola vez y se reparte a todos los destinos; si uno se cae, se reconecta solo sin afectar al resto.
- **Lienzo vertical simultáneo**: un segundo lienzo (1080×1920, 720×1280 o 4:5) con sus propias posiciones, recortes y visibilidad de cada fuente, que se codifica aparte. Cada destino elige qué lienzo recibe: emite en horizontal a YouTube y Twitch y en vertical a TikTok e Instagram a la vez.
- **Fuentes**: pantalla, ventana, cámara, imagen, vídeo, texto, color, cuenta atrás y **navegador** (páginas web y overlays con fondo transparente y CSS propio). Se mueven y redimensionan arrastrando en el preview (con imán a bordes y centro; `Shift` para deformar libremente).
- **Efectos** en las fuentes con imagen: máscara redondeada o circular, borde, sombra y **quitar el fondo de la cámara sin croma** (Vision, en el Neural Engine).
- **Escenas** con transición (corte, fundido o fundido a negro, de 150 ms a 1,5 s) y atajos `⌘1`…`⌘9`.
- **Audio**: micrófono y audio del sistema, con vúmetros, volumen y silencio por canal.
- **Codificadores** (VideoToolbox): H.264 por hardware, H.264 por software y HEVC por hardware (Enhanced RTMP). CBR o ABR, perfil, bitrate e intervalo de keyframes configurables. Audio AAC.
- **Grabación** local en MP4 o FLV reutilizando el flujo ya codificado (sin segunda codificación).
- **Estado en vivo**: bitrate por destino, frames perdidos, fps, CPU, memoria y **espectadores** de Twitch y YouTube.
- **Estado de la GPU**: la barra de estado muestra el uso de GPU en vivo y un punto verde, ámbar o rojo según si la composición (Metal) y la codificación van de verdad por GPU y hardware o han caído a la CPU, o si macOS limita el rendimiento (temperatura, modo de bajo consumo). Al hacer clic se ve cada etapa, por qué falla y un botón para arreglarlo.
- **Bitrate dinámico**: si un destino se satura, baja el bitrate de su lienzo hasta que la red se recupera y luego lo vuelve a subir poco a poco, en vez de limitarse a descartar frames o reconectar.
- **Comprobaciones antes de emitir**: avisa si el micrófono está silenciado o sin señal, si una fuente se ve en negro o no tiene imagen y si a un destino activo le falta la clave.
- **Twitch Enhanced Broadcasting**: Midulive pide a Twitch qué calidades quiere (según el Mac y los lienzos), las codifica todas en el Media Engine y las envía por una única conexión multipista (Enhanced RTMP v2), como OBS. Con **Dual Format** envía también el lienzo vertical. Si Twitch no lo ofrece, emite normal y lo indica.
- **Modo prueba de Twitch**: en Ajustes → Emisión → Twitch, Twitch recibe la emisión (también con Enhanced Broadcasting) pero no la publica ni avisa a los seguidores (`bandwidthtest`). El resultado se ve en Twitch Inspector.
- **Twitch y YouTube integrados**: inicia sesión y la clave de emisión se configura sola. Un panel lateral reúne el **chat de ambas plataformas** (leer, escribir y comandos de moderación de Twitch con autocompletado) y la **información del stream** de Twitch (título, categoría, etiquetas e idioma).
- **Mensajes del chat en el directo**: pasa el ratón por un mensaje y pulsa el botón para mostrarlo en pantalla (fuente «Mensaje del chat», que se añade sola y se coloca como cualquier otra).

## Por qué consume poco

- Captura, composición, preview y codificación comparten los mismos buffers de GPU (IOSurface): el vídeo nunca pasa por la CPU.
- Compositor propio en Metal que escribe directamente en NV12, el formato que consume el codificador.
- Si la escena no cambia, no se vuelve a componer: se reenvía el último frame.
- Lo caro sólo existe mientras se usa: el codificador vertical, mientras emites en vertical; el recorte de la persona, mientras alguna fuente visible lo pide; y cada página web, mientras se ve en alguna escena (sin preview visible ni emisión, la página se duerme y no se capturan frames).
- Sin preview visible ni emisión ni grabación nadie usa los frames: la captura de pantalla baja a 1 fps, los vídeos siguen su reloj y su audio sin decodificar la imagen (al volver se retoman donde van), el recorte de la persona se detiene y los vúmetros se leen 4 veces por segundo. Si sigue así 30 s, la cámara también se detiene; vuelve en una fracción de segundo en cuanto se usa.
- El preview se renderiza al tamaño exacto que ocupa en pantalla, sólo se repinta esa zona de la ventana y se pausa cuando la ventana no es visible. Los paneles de la ventana están cacheados: ni los frames del preview ni los vúmetros los reconstruyen.
- Textos, cuentas atrás y mensajes del chat se rasterizan con CoreGraphics (~1 ms, sin el contexto de CoreImage, que cuesta ~20 ms y ~150 MB por uso).
- Cliente RTMP/RTMPS y muxers MP4/FLV propios; no depende de ffmpeg.

## Uso

```sh
cargo run --release          # ejecutar
./scripts/bundle.sh          # generar dist/Midulive.app, firmarlo e instalarlo en /Applications
./scripts/make-icon.py       # regenerar el icono pixel-art (resources/AppIcon.icns)
cargo test                   # tests (incluye UI en ventana headless)
```

Requiere macOS 14 o superior y Rust estable.

1. Abre **Ajustes → Emisión** (`⌘,`), pega la clave de emisión de cada plataforma y actívala.
2. Añade fuentes con **+** en el panel Fuentes.
3. Mantén pulsado **Iniciar transmisión** hasta que se rellene (o `⇧⌘S`); para detenerla, igual. Grabación: `⇧⌘R` (se detiene con un clic).

macOS pedirá permiso de micrófono, cámara y grabación de pantalla la primera vez que se use cada uno.

### Notas por plataforma

| Plataforma | Dónde está la clave | Observaciones |
| --- | --- | --- |
| YouTube | YouTube Studio → Emitir en directo | Admite HEVC |
| Twitch | **Conectar con Twitch** en Ajustes → Emisión (o Panel del creador → Configuración → Emisión) | Máx. recomendado 8500 kbps. Enhanced Broadcasting opcional |
| Kick | Dashboard → Settings → Stream URL & Key | Usa la URL de servidor que te indique Kick |
| Instagram | Instagram web → Crear → Vídeo en directo | La clave caduca en cada directo (Midulive te pide la nueva al emitir); formato vertical |
| TikTok | LIVE Studio / LIVE Producer | Requiere acceso RTMP en tu cuenta; pega también la URL del servidor |
| X | Media Studio → Producer → Sources | Requiere Premium |

Con el lienzo vertical desactivado, todos los destinos reciben la misma resolución. Actívalo en **Ajustes → Vídeo** y elige en **Ajustes → Emisión** qué destinos lo reciben (Instagram y TikTok pasan a él solos). Con dos lienzos, la barra superior permite cambiar cuál se ve y se edita en el preview; el vertical va siempre en H.264 y la grabación es la del lienzo principal.

**Instagram** no deja reutilizar la clave: al terminar cada directo, Midulive la marca como gastada («Clave de un directo anterior» en Destinos). Al iniciar la transmisión te la pide: copia la nueva en Instagram y pulsa «Pegar y emitir». Se comprueba que no sea la anterior ni la URL del servidor; si copias la URL completa, se queda con la clave. También puedes elegir «Emitir sin Instagram».

**YouTube en horizontal y vertical a la vez**: en **Ajustes → Emisión → Añadir YouTube vertical** se crea una segunda señal de YouTube con otra clave (prográmala en YouTube Studio como otra emisión). Sale como un directo aparte, que YouTube muestra en el feed de Shorts. Su interruptor en el panel **Destinos** enciende también el lienzo vertical. El chat sigue los dos directos en el mismo panel, tus mensajes se envían a ambos y los espectadores se suman.

Los interruptores de **Destinos** funcionan también en pleno directo: al encender uno se suma al momento (y si es el primero de su lienzo arranca su codificador); al apagarlo se pide confirmación y el resto sigue emitiendo. Si es el último, se detiene la transmisión.

## Configuración

Se guarda en `~/Library/Application Support/Midulive/config.json` con permisos `600` (contiene las claves de emisión). La variable `MIDULIVE_CONFIG_DIR` permite usar un perfil alternativo.

### Conectar con Twitch

En **Ajustes → Emisión → Twitch**, pulsa **Conectar con Twitch**: se abre el navegador para autorizar Midulive (flujo de código de dispositivo de OAuth, sin contraseñas en la app). Al aceptar, Midulive obtiene la clave de emisión, activa el destino y muestra el panel de Twitch a la derecha del preview, con las pestañas **Chat** e **Información del stream**. El botón de la barra superior (o **Emisión → Mostrar / ocultar panel de Twitch**) lo muestra u oculta. La sesión se renueva sola y se guarda con el resto de la configuración.

Requiere el Client ID de una aplicación registrada en [dev.twitch.tv/console/apps](https://dev.twitch.tv/console/apps) con tipo de cliente **Público** (como URL de redirección vale `http://localhost`). Ponlo en `CLIENT_ID` (`src/twitch/mod.rs`) o en la variable `MIDULIVE_TWITCH_CLIENT_ID`, al compilar o al ejecutar.

### Conectar con YouTube

En **Ajustes → Emisión → YouTube**, pulsa **Conectar con YouTube**: se abre el navegador para autorizar con tu cuenta de Google (OAuth con PKCE; el navegador vuelve a un puerto local de Midulive). Midulive obtiene el servidor y la clave de emisión y añade el chat del directo al panel. El chat aparece cuando hay un directo activo.

Requiere un cliente OAuth de tipo **App de escritorio** en [Google Cloud Console](https://console.cloud.google.com/apis/credentials), con la **YouTube Data API v3** activada y tu cuenta como usuario de prueba en la pantalla de consentimiento. Pon el Client ID (y el secreto, que en las apps de escritorio no es confidencial) en `src/youtube/mod.rs` o en `MIDULIVE_YOUTUBE_CLIENT_ID` / `MIDULIVE_YOUTUBE_CLIENT_SECRET`.

La API de YouTube sólo permite leer el chat sondeando (5 unidades de cuota por consulta, 10 000 al día por defecto): Midulive consulta cada 4 s con el chat activo y espacia hasta 12 s cuando está en calma. Enviar un mensaje cuesta 20 unidades.

### Importar desde OBS

```sh
cargo run --release -- --import-obs --dry-run   # ver qué se importaría
cargo run --release -- --import-obs             # importar (con Midulive cerrado)
```

Toma el perfil y la colección de escenas activos de OBS: lienzo y fps, codificador, bitrates, carpeta de grabación, reconexión, servicio de emisión y salidas de Aitum Multistream (con sus claves), micrófono (con la ganancia de sus filtros) y escenas del lienzo principal con pantallas, cámaras, imágenes, colores, textos y su posición, escala y recorte. Las cuentas atrás de `cd.twitch-countdown.com` pasan a ser cuentas atrás nativas y el resto de fuentes de navegador, fuentes de navegador de Midulive (con su tamaño, fps y CSS). Las escenas se sustituyen, los destinos se añaden a los existentes y se guarda una copia de la configuración anterior. El informe final lista lo que no tiene equivalente (lienzos secundarios, filtros, escenas anidadas…). `--obs-dir <carpeta>` usa otra instalación de OBS.

## Diagnóstico

```sh
# Prueba de extremo a extremo sin interfaz: compone, codifica, graba y emite.
cargo run -- --selftest --secs 5 rtmp://127.0.0.1:1935/live
cargo run -- --selftest --list     # pantallas, ventanas, cámaras y micrófonos detectados
```

Opciones del selftest: `--hevc`, `--software`, `--flv`, `--camera`, `--mic`, `--display`, `--window <id>`, `--video <ruta>`, `--browser <url>`, `--effects` (círculo, borde y sombra en la cámara o el vídeo), `--remove-bg`, `--vertical` (el último destino recibe el lienzo vertical), `--late-vertical` (con `--vertical`, ese destino entra a un tercio de la prueba y sale a dos tercios, con la emisión en marcha), `--preview-vertical`, `--transition` y `--snapshot <ruta.png>` (guarda el preview; con `--transition`, también un fotograma a mitad del fundido).

### Fuente de navegador

Usa WebKit (el motor de Safari) en una ventana fuera de pantalla y captura la página a los fps de la fuente (10–60). Admite URLs `http(s)` y archivos HTML locales, con fondo transparente y CSS inyectado (por defecto el mismo que OBS). Sólo se carga mientras la fuente se ve en alguna escena; sin preview ni emisión, la página se pausa. El audio de la página no se captura.

## Arquitectura

```
src/
  config.rs            configuración persistente (escenas, fuentes, destinos, salida)
  engine/
    core.rs            hilo de composición (dos lienzos, transiciones), codificación por lienzo, bitrate dinámico, estadísticas
    compositor.rs      composición Metal → NV12 (máscaras, bordes, sombras y recorte de persona en el shader)
    segment.rs         quitar el fondo: máscara de la persona con Vision
    browser.rs         fuente de navegador (WKWebView fuera de pantalla)
    devices.rs         ScreenCaptureKit (pantalla, ventana, audio) y AVFoundation (cámara, micro)
    video_encoder.rs   VideoToolbox (H.264 / HEVC)
    audio.rs           mezclador y AAC (AudioToolbox)
    rtmp.rs, flv.rs    cliente RTMP(S) y empaquetado FLV / AMF0
    output.rs          reparto multistream con reconexión (y llenado de colas para el bitrate dinámico)
    recorder.rs        grabación MP4 / FLV
  twitch/
    http.rs            cliente HTTPS mínimo sobre rustls
    api.rs             OAuth (código de dispositivo) y API Helix: clave, canal, categorías
    chat.rs            chat por IRC sobre TLS, con reconexión
    commands.rs        comandos del chat (/ban, /slow, /raid…) vía API
  youtube/
    pkce.rs            PKCE con CommonCrypto (sin dependencias)
    api.rs             OAuth de Google (puerto local) y API: canal, clave, directo, chat
    chat.rs            sondeo adaptativo del chat y envío de mensajes
  ui/                  interfaz GPUI (chat.rs: chat combinado y mensaje en directo;
                       live_panel.rs: panel lateral; twitch.rs, youtube.rs: sesiones)
```
