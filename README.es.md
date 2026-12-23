<!-- i18n-switch -->
[English](README.md) · [Polski](README.pl.md) · **Español**
<!-- /i18n-switch -->

# gpu-over-wifi

Comparte una GPU doméstica potente entre tus dispositivos: ejecuta grandes modelos de IA, juega en un portátil débil como si tuviera la tarjeta gráfica potente y deja que el servidor decida quién usa la GPU.

> **Estado: proyecto de investigación temprano.** Las cosas funcionan en el laboratorio, todavía no en el uso diario. Solo Linux por ahora (el cliente Windows está planificado). Resultados por juego: [Mediciones](#measurements) (al final).

## Cyberpunk 2077 en una GPU remota: de 2 FPS a **32 FPS** (y sigue subiendo)

![Cyberpunk 2077 (DirectX 12 mediante Proton) ejecutándose en pantalla completa a 1080p en un escritorio con Ryzen 5 1600X, renderizado en una RTX 3090 Ti remota: benchmark integrado de unos 32 FPS de media, 52 de máximo](docs/images/cyberpunk-2077-benchmark-remote-rtx3090ti.jpg)

**Cyberpunk 2077**, un juego de DirectX 12 que se ejecuta mediante Proton y vkd3d-proton en un escritorio con una CPU débil (Ryzen 5 1600X), dibujado por una RTX 3090 Ti en otra máquina a través de un cable de 2,5 Gb/s, benchmark integrado, **1920x1080 en pantalla completa, mismos ajustes en cada ejecución** (la captura es un fotograma de una de esas ejecuciones; como referencia, el mismo PC con su propia GTX 1080 Ti (11 GB), más débil, obtiene ~86 FPS en el ajuste predefinido Bajo con FSR, mínimo 65 (nuestras ejecuciones remotas usan un ajuste predefinido Personalizado con sombras y LOD medios, así que la comparación es aproximada), por lo que la configuración con la RTX 3090 Ti remota sigue lejos de lo que la máquina hace en local. Con esos ajustes, el juego probablemente está limitado por la CPU débil, de modo que una tarjeta más rápida no aumentaría mucho la cifra local):

| Fecha | FPS medio | Pico | Qué cambió |
|---|---|---|---|
| primer intento | 2-5 | | llegó a arrancar |
| 2026-11-05 | 7,6 | 38 | muchos viajes de ida y vuelta por fotograma, contención de bloqueos |
| 2026-11-21 mañana | 15,5 | | |
| 2026-11-21 tarde | 25,5 (25,0-25,8 en ejecuciones repetidas) | 57 | la lectura de resultados de la GPU ahora viaja de forma diferencial en el mismo viaje de ida y vuelta que la espera, canal de lectura, lecturas sin bloqueo, autoajuste |
| 2026-11-21 noche | 28,1 (27,7-28,1) | 56 | servidor perfilado con `perf`: se eliminaron dos puntos calientes en el hilo crítico |
| 2026-11-21 madrugada | 29,4 | 55 | códec de escritura de memoria elegido según la velocidad del enlace (LZ4 en >= 2 Gb/s), FPS mínimo sube de 14 a 17 |
| **2026-11-21 muy tarde** | **32,0** | **52** | las respuestas del servidor salen inmediatamente en lugar de esperar a que se vacíe la cola; FPS mínimo 19 |

El juego realmente se ejecuta en el cliente; solo la tarjeta gráfica es remota. Sin generación de fotogramas, sin trucos de resolución, sin perfiles por juego: el mismo código de controlador sirve para todos los juegos. Cada cifra es una ejecución medida del repositorio ([`docs/measurements`](docs/measurements/2026-11-19-desktop/README.md), ejecuciones en [`cp-bench-runs.tsv`](docs/measurements/cp-bench-runs.tsv), reproducir con `tools/cp-bench.sh`), incluidas las ideas que **no** ayudaron (registradas con sus cifras). Todavía no es fluido (el mínimo es ~14 FPS y el fotograma es una cadena de ~28 viajes de ida y vuelta dependientes), y el trabajo continúa.


![FurMark (Vulkan) ejecutándose en un portátil con Ryzen 5 4500U, renderizado en una RTX 3090 Ti remota: 98 FPS de media, 1280x720](docs/images/furmark-remote-rtx3090ti.png)

*FurMark (Vulkan) ejecutándose en un portátil Ryzen, dibujado por la RTX 3090 Ti en otra máquina a través de un cable de 1 Gb/s, devuelto como H.264: 1280x720, 98 FPS de media durante 10 s (mín. 68, máx. 110; la ventana muestra la tarjeta remota). Es una prueba de estrés de GPU, pero aquí la GPU remota está casi inactiva, así que el límite es nuestro transporte, no la tarjeta; eso es lo que estamos optimizando.*

![American Truck Simulator (Vulkan nativo) ejecutándose en un portátil Ryzen, renderizado en una RTX 3090 Ti remota](docs/images/ats-remote-rtx3090ti.png)

*American Truck Simulator (juego Vulkan nativo de Linux) en la cabina del portátil Ryzen 5 4500U, dibujado por la RTX 3090 Ti en otra máquina a través de un cable de 1 Gb/s: **68-72 FPS** en escenas ligeras (un día antes eran 3-45 FPS). En una escena de cabina concurrida con espejos baja a unos 6 FPS porque el juego reescribe ~17 MB de memoria mapeada por fotograma. La superposición de velocidad de fotogramas no estaba activada en esta captura; las cifras provienen de las estadísticas propias del controlador ([`docs/measurements/2026-11-04-ats`](docs/measurements/2026-11-04-ats/README.md)).*

![vkQuake ejecutándose en un portátil Ryzen mediante el controlador remoto](docs/images/vkquake-remote-rtx3090ti.png)

*¿Puede ejecutar Doom? Doom no, pero **Quake** sí: vkQuake (Vulkan nativo, episodio shareware) en el portátil Ryzen con el controlador remoto, una demo cronometrada de 6 237 fotogramas a **54 FPS** (34-77) con la RTX 3090 Ti en otra máquina ([`docs/measurements/2026-11-06-vkquake`](docs/measurements/2026-11-06-vkquake/README.md)).*

![Black Book ejecutándose en un portátil Ryzen, renderizado en una RTX 3090 Ti remota: 59,7 FPS](docs/images/blackbook-remote-rtx3090ti.png)

*Black Book (Proton, DXVK) en el portátil Ryzen, dibujado por la RTX 3090 Ti en otra máquina: **40-60 FPS** con el contador propio del juego ([`docs/measurements/2026-11-05-blackbook`](docs/measurements/2026-11-05-blackbook/README.md)).*

![GravityMark 1.89 (Vulkan) ejecutándose en un portátil Ryzen, renderizado en una RTX 3090 Ti remota: 35,9 FPS](docs/images/gravitymark-remote-rtx3090ti.png)

*GravityMark 1.89 (Vulkan, 20 000 asteroides, 1280x720) en el portátil Ryzen, dibujado por la RTX 3090 Ti en otra máquina: **30-36 FPS** con la superposición propia del benchmark (FPS, puntuación 3 993). Esa mañana no arrancaba en absoluto; se corrigieron cinco puntos de entrada de Vulkan ausentes o rotos, y la velocidad de fotogramas pasó de 8 -> 17 -> 31 -> 36 FPS en una hora a medida que los atajos de lectura diferida y asignación de descriptores se extendían a su memoria y sus grupos ([`docs/measurements/2026-11-05-gravitymark`](docs/measurements/2026-11-05-gravitymark/README.md)).*


## Qué hay aquí

- **Concentrador de GPU** (`hub-server`, `hub-client`, `hub-proto`): un servidor pequeño que vigila la GPU, actúa como proxy de peticiones de IA (API compatible con OpenAI delante de Ollama) y decide quién usa la GPU y cuándo, para que un modelo grande y un juego no peleen por la VRAM. También puede ejecutar modelos grandes como DeepSeek mediante InferSSD (Apache-2.0) en una sola tarjeta de consumo, transmitiendo los pesos desde una unidad NVMe.
- **Vulkan remoto** (`gpu-icd`, `gpu-renderd`, `gpu-vkgen`, `gpu-vkcodec`, `gpu-wire`, `gpu-proto`): un controlador Vulkan escrito desde cero para el *cliente* que reenvía comandos gráficos por la red a un demonio en el *servidor*, que los ejecuta en la GPU real y devuelve la imagen. Para la aplicación, la tarjeta del servidor parece una GPU instalada localmente.
- **Vídeo** (`gpu-nvenc`, `gpu-vaapi`, `gpu-h264`): los fotogramas se devuelven sin pérdida (LZ4) o como H.264 (codificado por hardware en NVIDIA, decodificado por hardware mediante VA-API en el portátil).

## Estado actual

| Funciona | Todavía no |
|---|---|
| La RTX remota aparece en `vulkaninfo`; `vkcube` renderiza en ella y se muestra en local; **juegos reales funcionan**: American Truck Simulator 68-72 FPS (escenas ligeras), **Cyberpunk 2077 a 1080p: ~32 FPS de media** (desde 2-5), **Shadow of the Tomb Raider (DirectX 12) ~43 FPS** y **Rise of the Tomb Raider (DirectX 12) ~48 FPS** a 1080p, Hamster Hunter 21-34 FPS, FurMark ~93 FPS | Juegos pesados fluidos: Cyberpunk 2077 (DirectX 12 mediante Proton) promedia ~32 FPS pero baja a ~19, y las escenas concurridas (cabina de ATS) caen a ~6 FPS; ambos están limitados por los viajes de ida y vuelta de la red, plan en [`docs/consult/11-next-steps.md`](docs/consult/11-next-steps.md) |
| Transporte de fotogramas LZ4 y H.264, seleccionable (`GPU_ICD_CODEC`) | Controlador cliente Windows, HEVC |
| Proxy de IA con planificación consciente de la VRAM, DeepSeek mediante InferSSD | Reservas de sesión de juego en el planificador |

## Desarrollo independiente

Los productos comerciales de este ámbito son cerrados, así que no había nada que copiar: no tuvimos acceso ni usamos código fuente, binarios, especificaciones de protocolo ni documentación interna de ningún producto de este tipo. Partimos de la descripción pública y general del problema (una GPU remota es un problema de latencia y ancho de banda) y únicamente de material disponible abiertamente: el registro y la especificación de Vulkan de Khronos, la documentación del cargador de Vulkan y de la interfaz ICD, controladores de código abierto y la documentación del núcleo de Linux, y la documentación de las bibliotecas de compresión que usamos. Cada técnica de este repositorio fue diseñada, implementada y medida por nosotros. Cuando las afirmaciones públicas sobre lo que es posible no podían comprobarse, medimos nosotros mismos, y varias ideas que sonaban prometedoras no funcionaron (están registradas con sus cifras en [`docs/measurements`](docs/measurements/2026-11-05-rottr/README.md) y `AGENTS.md`).

<a id="test-hardware"></a>

## Hardware de prueba

| Rol | Máquina | CPU | RAM | GPU | Almacenamiento | SO |
|---|---|---|---|---|---|---|
| Cliente (portátil) | Lenovo ThinkPad 20JNS5UQ0N | Intel Core i5-6300U, 4 hilos | 8 GB | Intel HD Graphics 520 (Skylake GT2) | – | Arch Linux (Omarchy), Hyprland/Wayland |
| Cliente 2 (portátil, usado para las mediciones de juegos) | Portátil Acer (nombre de equipo `wasyl-V1-12`) | AMD Ryzen 5 4500U, 6 núcleos / 6 hilos | 6,6 GB utilizables (ampliación a 16 GB planificada) | AMD Radeon Vega (Renoir) integrada + Radeon 550X (Polaris 12) dedicada, ambas desactivadas para los juegos | – | Ubuntu 26.04.1, núcleo 7.0.0-42, GNOME/Wayland |
| Cliente 3 (escritorio, usado para las mediciones de Cyberpunk y Tomb Raider) | escritorio personalizado (nombre de equipo `wasyll`) | AMD Ryzen 5 1600X, 6 núcleos / 12 hilos | 16 GB (15,5 GB utilizables) | NVIDIA GTX 1080 Ti 11 GB (solo usada para las ejecuciones nativas de referencia; las ejecuciones remotas usan la tarjeta del servidor) | Micron 2450 NVMe 512 GB | Arch Linux (Omarchy), Hyprland/Wayland, Proton (compilación CachyOS) mediante Heroic |
| Servidor A ("gpu-hub") | escritorio | AMD Ryzen 9 5900XT, 16 núcleos | 64 GB DDR4 (plataforma AM4) | NVIDIA RTX 3090 Ti, 24 GB, controlador 580.178 | Kingston NVMe 2 TB (PCIe 4) | Ubuntu 26.04 |
| Servidor B | escritorio | AMD Ryzen 9 5950X, 16 núcleos | 64 GB DDR4 (plataforma AM4) | NVIDIA RTX 3090, 24 GB, controlador 580.105 | ADATA SX8200 NVMe 2 TB + SSD 1 TB | Ubuntu 24.04 |

Cliente 3 (escritorio): cable directo de 2,5 Gb/s al servidor A, unos 0,16 ms de viaje de ida y vuelta. Enlace cliente-A: cable Ethernet directo de 1 Gb/s, ~0,2 ms de viaje de ida y vuelta. Cliente 2 (el portátil Ryzen, todas las cifras de juegos de abajo): cable directo de 1 Gb/s al servidor A mediante su NIC integrada Realtek RTL8111/8168 (0,15 ms de viaje de ida y vuelta, `rx-usecs 0`) o un adaptador USB 3 Gigabit (RTL8153, ~0,37 ms, menos estable); el Wi-Fi es Realtek RTL8723BE y no se usa para renderizar. Cliente-B: VPN (no se usa para las cifras de abajo).
El *tipo* de RAM se deduce de la plataforma (Ryzen 5000 en AM4 solo admite DDR4); la velocidad y las latencias de los módulos no se leyeron porque requiere root (`dmidecode`) y se marcan como pendientes.

## Pruébalo

Consulta [`docs/TESTING-OTHER-MACHINE.md`](docs/TESTING-OTHER-MACHINE.md) para compilar el demonio del servidor y el controlador del cliente y ejecutar `vkcube` con ellos. Notas de diseño: [`docs/DESIGN-remote-gpu.md`](docs/DESIGN-remote-gpu.md), [`docs/DESIGN-game-streaming.md`](docs/DESIGN-game-streaming.md). El registro de estado del trabajo es [`AGENTS.md`](AGENTS.md).

## Ayúdanos a probar

Queremos informes de **otros portátiles, escritorios, GPU y redes**: todo lo medido hasta ahora se hizo en un cliente y un servidor. Si tienes una máquina Linux con una GPU NVIDIA potente y otra máquina Linux en un cable de 1 Gb/s, puedes probar un juego en unos 30 minutos y enviarnos cifras (o simplemente "se bloqueó al instante", que también es útil). Qué necesitas, cómo ejecutarlo, qué contiene el informe y dónde enviarlo: [`docs/CALL-FOR-TESTERS.md`](docs/CALL-FOR-TESTERS.md);
el informe lo recopila [`tools/collect-report.sh`](tools/collect-report.sh) (hardware, enlace, estadísticas del controlador; sin tokens) y se envía a una incidencia nueva usando la plantilla *Test report*.

## Apoya el proyecto

Si esto te resulta útil y quieres ayudarlo a avanzar (una máquina de pruebas más rápida, más hardware para probar), puedes donar mediante PayPal a **wasyl@o2.pl**:
[**Donar con PayPal**](https://www.paypal.com/donate?business=wasyl%40o2.pl&no_recurring=0&item_name=gpu-over-wifi&currency_code=PLN).
Las donaciones no cambian los términos de la licencia (ver más abajo) y no son necesarias para usar o probar el proyecto.

## Seguridad

El demonio de GPU remota **no está reforzado para redes no confiables**. Un cliente con el token puede ejecutar comandos Vulkan arbitrarios en la GPU del servidor, y un flujo de comandos mal formado puede bloquear el controlador del fabricante. Úsalo solo en un enlace confiable (por ejemplo, un cable directo o una VPN), vincúlalo únicamente a esa interfaz y mantén privado el archivo de token (`chmod 600`).

## Material de terceros

`third_party/vk.xml` y las cabeceras de Vulkan provienen de Khronos (Apache-2.0); `third_party/nvenc/nvEncodeAPI.h` proviene de `nv-codec-headers` (aviso de estilo MIT conservado en el archivo, ver su README). Los tipos de VA-API se generan a partir de las cabeceras del sistema `libva` (MIT).

## Licencia

Desde la versión 0.3.0: [Functional Source License 1.1 (FSL-1.1-ALv2)](LICENSE). Puedes usar, copiar, modificar y redistribuir el código para cualquier propósito excepto un **Uso Competitivo** (ofrecerlo a terceros como producto o servicio comercial que lo sustituya); cada versión pasa automáticamente a Apache-2.0 dos años después de su publicación. Licencia comercial para uso competitivo: contacta con el autor mediante GitHub. Las versiones hasta la 0.2.2 se publicaron bajo Apache-2.0, ver [`docs/LICENSE-HISTORY.md`](docs/LICENSE-HISTORY.md).

<a id="measurements"></a>

## Mediciones

Todas las cifras provienen de ejecuciones únicas de laboratorio, no de estadísticas: trátalas como órdenes de magnitud. Los resultados están agrupados **por aplicación**; dentro de cada grupo, el **resultado más reciente aparece primero** y el más antiguo al final. La máquina en la que se midió cada resultado es una columna, no un encabezado. Las máquinas de prueba se enumeran en [Hardware de prueba](#test-hardware). Reproduce con `GPU_ICD_STATS=1` (cliente) y las herramientas de `tools/` (`tools/cp-bench.sh`, `tools/ab-run.sh`).

### Cyberpunk 2077 (DirectX 12 -> vkd3d-proton -> `VK_EXT_descriptor_buffer`)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-12-22 (noche) | mismo escritorio; nativo en la misma máquina: **88,5 FPS** (GTX 1080 Ti) | **39,6-40,5 FPS** con y sin depuración del cliente; escaneo fuera del bloqueo, caliente/frío, límites de núcleos, reloj del servidor: todo neutro o peor | el fotograma no está limitado por el escaneo, el servidor (hilo de control ~40 % ocupado, envío completado en 0,41 ms), el reloj ni la contención de núcleos; el 84 % de los viajes de ida y vuelta son `vkWaitSemaphores`, 43 k son descriptores de imagen (los hilos despachadores se bloquean ~7 % del tiempo en ellos); no se alcanzó un objetivo de +50 %; [`docs/measurements/2026-12-21-reinstall`](docs/measurements/2026-12-21-reinstall/README.md) |
| 2026-12-22 | mismo escritorio | **40,2-40,5 FPS** caché caliente, 4 ejecuciones intercaladas; repeticiones de referencia 36,9 / 39,0 / 38,8 | `GPU_ICD_HOTCOLD=1` no marca diferencia (40,5 / 40,2 frente a 40,2 / 40,3) y el tiempo de escaneo bajo bloqueo es igual (54-56 s): el escaneo no limita los FPS; [`docs/measurements/2026-12-21-reinstall`](docs/measurements/2026-12-21-reinstall/README.md) |
| 2026-12-21 | mismo escritorio tras reinicio (prefijo Wine nuevo, núcleo 7.2.15) | **39,3 FPS de media** caché caliente (mín. 25,8, máx. 57,2); 31,2 en la primera ejecución con caché de sombreadores fría | una ejecución de cada, la configuración cambió, así que todavía no se atribuye a ningún cambio de código; contador de escaneo: el lote de comandos nunca está vacío antes de una consulta (0 de 63 816), omitir el escaneo no tiene sentido; [`docs/measurements/2026-12-21-reinstall`](docs/measurements/2026-12-21-reinstall/README.md) |
| 2026-11-22 | mismo escritorio | **31,5-32,3 FPS de media**, máx. ~50 (mín. ~19-20) | sin regresión tras los cambios de memoria dispersa y descriptores; una prueba de obtención especulativa de descriptores de imagen dio 31,55 / 31,90 / 31,86 FPS (activado / desactivado / activado): ruido, no se adoptó |
| 2026-11-21 (muy tarde) | mismo escritorio | **32,0 FPS de media**, máx. 52 (mín. ~19,3) | el servidor retenía sus respuestas hasta que se vaciaba toda la cola de peticiones listas, de modo que una consulta corta esperaba detrás de esperas bloqueantes; ahora cada respuesta sale inmediatamente (hallado midiendo el tiempo de cada fase de una llamada, no adivinando) |
| 2026-11-21 (madrugada) | mismo escritorio | **29,4 FPS de media**, máx. 55 (mín. ~17,2) | en enlaces de 2 Gb/s o más rápidos, el códec de escritura de memoria ahora es LZ4 (desempaquetado por el hilo lector del servidor en lugar de su hilo de ejecución); los enlaces más lentos mantienen zstd, elegido según la velocidad de la interfaz |
| 2026-11-21 (noche) | mismo escritorio, tras dos correcciones de perfilado en el servidor | **27,7-28,1 FPS de media**, máx. 56 (mín. ~15,7) | el perfilado del servidor con `perf` encontró dos puntos calientes absurdos en el hilo crítico: un escaneo completo del registro de manejadores en cada lectura de memoria (9 % de CPU) y una tormenta de llamadas al sistema para contar CPUs (5,6 %); 26,5 tras la primera corrección, 28 tras la segunda |
| 2026-11-21 (tarde) | escritorio Ryzen 5 1600X, 2,5 Gb/s, benchmark integrado, 1920x1080 en pantalla completa | **25,0-25,8 FPS de media, máx. 57** (mín. ~14); en el mismo PC con su propia GTX 1080 Ti, más débil, ~86 FPS (predefinido Bajo, FSR) | el fotograma es una cadena de ~28 puntos de sincronización dependientes, cada uno pagaba un viaje de ida y vuelta por la lectura de resultados de la GPU en la CPU. Las ventanas de lectura calientes (17 ventanas fijas de 64 KB, ~55 lecturas por fotograma) se leen de forma diferencial en el mismo viaje de ida y vuelta que la espera (el servidor devuelve solo las páginas modificadas), más un canal de lectura dedicado, lectura diferida sin bloqueo, autoajuste, correcciones del servidor (contextos de controlador con fugas hacían que `vkCreateDevice` tardara 8-126 s tras ~28 sesiones). Probado y **rechazado tras medir**: escaneo fuera del bloqueo global, precarga de descriptores, prioridades de hilos, variantes de compresión. Detalles: [`docs/measurements/2026-11-19-desktop`](docs/measurements/2026-11-19-desktop/README.md) |
| 2026-11-21 (mañana) | mismo escritorio | 14,7-16,2 FPS de media | antes de la lectura diferencial |
| 2026-11-05 | portátil Ryzen 5 4500U, 1 Gb/s, 1080p, sesión de 14 minutos | **7,6 FPS de mediana** (p10 7,2, p90 10,6, hasta 38 en escenas tranquilas), latencia de fotograma ~18 ms; veredicto del probador: jugable | 76 viajes de ida y vuelta por fotograma (43 son esperas de semáforo), contención del bloqueo de instancia, 5 MB de escrituras de memoria por fotograma; [`docs/measurements/2026-11-05-cyberpunk`](docs/measurements/2026-11-05-cyberpunk/README.md) |
| 2026-11-04 | mismo portátil | 4-5 FPS (2-4 antes) | primeras ejecuciones |

### Rise of the Tomb Raider (Epic, Proton, DX11/DXVK, benchmark integrado, Full HD, alto)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-12-22 (tras el reinicio y la reinstalación, versión 0.3.89, DX11/DXVK) | mismo escritorio, 2,5 Gb/s, vsync desactivado, ventana del juego en modo ventana + compositor en pantalla completa (Super+F) | **Total 47,4-47,9 FPS** en cuatro ejecuciones alternadas (con diagnósticos 47,6 / 47,9, limpio 47,4 / 47,7; más una ejecución limpia anterior 47,7): Spine of the Mountain 60,1-60,2, Prophet's Tomb 39,3-40,7, Geothermal Valley 32,2-32,9; mejor marca anterior 44,6 (+7 %); nativo 108,0 | los diagnósticos del cliente (`GPU_ICD_STATS`, `GPU_ICD_LOG`) no tienen efecto medible (dispersión < 1 %). Dos ejecuciones anteriores dieron 58,7-59,8 (Spine 77-79): en ese momento la ventana del juego estaba en mosaico junto a Heroic (no en pantalla completa, menos píxeles), que es la causa probable, no verificada. El modo de pantalla completa propio del juego se cuelga al crear la ventana en la nueva configuración (incidencia abierta). Nueva compilación de Proton/umu, `-nolauncher`; detalles en [`docs/measurements/2026-12-21-reinstall`](docs/measurements/2026-12-21-reinstall/README.md) |
| 2026-11-22 (modo DirectX 12, vkd3d-proton) | escritorio Ryzen 5 1600X, 2,5 Gb/s, vsync desactivado | **Total 48,4 FPS** (Mountain Peak 58,9, Syria 43,2, Geothermal Valley 42,3; DX11 en la misma sesión: 44,7; DX11 nativo 108,0) | DX12 funciona tras el soporte de recursos dispersos (consultas de formatos dispersos, requisitos de memoria dispersa). La primera ejecución DX12 fue de 18,3 FPS con paradas de hasta 10 s en las dos primeras escenas (compilación de sombreadores con caché fría en el servidor) y 41,5 FPS en la tercera; la segunda ejecución, con caché caliente, es fluida (p99 de tiempo de fotograma 33-68 ms). Una ejecución por variante; captura: [`docs/measurements/2026-11-19-desktop/rottr-dx12-48fps.png`](docs/measurements/2026-11-19-desktop/rottr-dx12-48fps.png) |
| 2026-11-22 (DX11, versión 0.3.74) | mismo escritorio | **Total 44,6-44,7 FPS** (Mountain Peak 60,0-60,1, Syria 39,5-40,0, Geothermal Valley 33,2-33,5) | dos ejecuciones repetidas coinciden dentro del 0,2 %; [captura](docs/measurements/2026-11-19-desktop/rottr-dx11-44fps-0.3.74.png) |
| 2026-11-22 | escritorio Ryzen 5 1600X, 2,5 Gb/s, vsync desactivado | **Total 44,3 FPS** (Mountain Peak 60,2, Syria 39,8, Geothermal Valley 32,8; 28,3 dos días de trabajo antes, 41 % del nativo 108,0) | la CPU del cliente es el cuello de botella, así que el controlador ahora gasta menos de ella: conversión NV12 a BGRA en SSE4.1 (3 veces más barata), contadores de tiempo del servidor desactivados y nivel de zstd elegido según la utilización del enlace (nivel rápido mientras el enlace tiene margen, 43,5 -> 44,3) |
| 2026-11-21 (noche) | escritorio Ryzen 5 1600X, 2,5 Gb/s, vsync desactivado | **Total 41,2 FPS** (Mountain Peak 59,4, Syria 35,8, Geothermal Valley 28,3); p99 de tiempo de fotograma en la peor escena 107 -> 79 ms | el freno de fotogramas en vuelo esperaba dentro del bloqueo global y congelaba todos los hilos del juego hasta 100 ms (ahora espera fuera de él); el códec ya no cambia a LZ4 a mitad de sesión (eso dejaba el enlace ~90 % ocupado: 35,9 FPS); se añadió herramienta de volcado de picos de fotograma |
| 2026-11-21 (referencia) | mismo escritorio, GTX 1080 Ti nativa (11 GB, más débil que la RTX 3090 Ti del servidor), vsync desactivado | Total **108,0 FPS** (Mountain Peak 165,2, Syria 82,0, Geothermal Valley 76,9); la ejecución remota de abajo alcanza el 37 %; p99 de tiempo de fotograma 20 ms nativo frente a 33-107 ms remoto | una ejecución nativa, probablemente limitada por CPU a 1080p; el tiempo de fotograma remoto es ~2,4 veces el nativo y sigue la misma forma a lo largo de la escena |
| 2026-11-21 (tarde-noche) | escritorio Ryzen 5 1600X, 2,5 Gb/s, vsync desactivado | **Total 40,2 FPS** (Mountain Peak 56,7, Syria 33,0, Geothermal Valley 30,9; 28,3 por la mañana) | este juego sube 440-500 MB/s de escrituras de memoria, así que necesita el códec de compresión zstd con prefijo (LZ4 dejaba el enlace 70-80 % ocupado: 36,5 FPS); el códec ahora se elige de forma adaptativa por sesión (empieza con zstd, cambia a LZ4 solo cuando el tráfico se mantiene bajo); el freno de fotogramas en vuelo ya no se desactiva definitivamente al arrancar (latencia de menú 700 ms -> 50 ms); capturas en [`docs/measurements/2026-11-19-desktop`](docs/measurements/2026-11-19-desktop/README.md) |
| 2026-11-21 (tarde) | escritorio Ryzen 5 1600X, 2,5 Gb/s | **Total 36,5 FPS** (28,3 por la mañana; escena 1 56,3, Prophet's Tomb 28,3, Geothermal Valley 25,0; una ejecución manual, sin repeticiones) | el canal de lectura estaba vinculado a una sesión Vulkan, de modo que la memoria de otras instancias del juego esperaba 30 s por un fotograma que nunca llegaba; canal por sesión más una corrección de desbordamiento de número de fotograma de 16 bits; detalles en [`docs/measurements/2026-11-19-desktop`](docs/measurements/2026-11-19-desktop/README.md) |
| 2026-11-21 | escritorio Ryzen 5 1600X, 2,5 Gb/s | **Total 28,3-28,5 FPS** (Mountain Peak 29,9, Syria 28,6, Geothermal Valley 26,6); lo mismo con las opciones nuevas desactivadas: 28,5 | DX11/DXVK no tiene ventanas de lectura fijas, así que la lectura diferencial no se aplica; [`docs/measurements/2026-11-21-rottr-desktop`](docs/measurements/2026-11-21-rottr-desktop/README.md) |
| 2026-11-05 | portátil Ryzen 5 4500U, 1 Gb/s | **Total 25-26 FPS** (Mountain Peak ~38-40, Syria ~18, Geothermal Valley ~19); 9,6 FPS al inicio de esa ronda, 1-2 FPS en el primer intento | varias instancias Vulkan por proceso enrutadas correctamente, memorias locales de dispositivo completas leídas mediante una copia de GPU; zstd con el contenido enviado anteriormente como diccionario (bytes en el cable -53 %), CRC32C por hardware, memorias de búfer de descriptores no refrescadas, `vkWaitSemaphores` largos devueltos antes con el servidor ejecutándolos en orden de flujo (auditado, 0 fallos); compilaciones idénticas difieren aproximadamente +-4 %; [`docs/measurements/2026-11-05-rottr`](docs/measurements/2026-11-05-rottr/README.md) |

### Tomb Raider (2013, Game of the Year Edition, Proton, benchmark integrado)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-12-22 (mediante el ICD) | mismo escritorio | **no arranca** | `TombRaider.exe` es un ejecutable de 32 bits: el cargador Vulkan de 32 bits de DXVK no puede ver nuestro ICD de 64 bits (`DxvkInstance::createInstance: Failed to create Vulkan instance`). Necesita una compilación de 32 bits (i686) de `libgpu_icd` y su manifiesto; lo mismo se aplica a todos los juegos de 32 bits |
| 2026-12-22 (referencia nativa) | escritorio Ryzen 5 1600X, GTX 1080 Ti nativa | **198,0 FPS de media** (mín. 116,6, máx. 254,0) | captura de las estadísticas integradas; todavía no medido mediante el ICD |

### Shadow of the Tomb Raider (Epic, Proton, DirectX 12 -> vkd3d-proton, benchmark integrado, Full HD, alto)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-12-23 22:02 (versión 0.3.110, DX12, caché de tuberías del servidor CALIENTE: 123 MB cargados desde disco) | mismo | **43,6 FPS de media** (6 872 fotogramas) | Por cada 10 s: 56, 45, 49, 30, 42, 45, 46, 54, 58, 59, 42, 33, 31, 33, 34, 31, idéntico a la ejecución con caché fría (44,3): la caché de tuberías persistente no tiene efecto medible en los FPS de SOTTR ni en el tiempo de la primera escena. |
| 2026-12-23 20:52 (versión 0.3.106, DX12, caché de tuberías del servidor activada, primera ejecución de SOTTR con ella = fría para este juego) | mismo | **44,3 FPS de media** (6 989 fotogramas) | Por cada 10 s: 56, 45, 50, 31, 43, 46, 48, 56, 58, 59, 43, 34, 32, 34, 34, 31: sin caída a 12 FPS en el segundo 40-50. La caché estaba fría para SOTTR (escribió 113-120 MB durante la ejecución), así que la caída anterior no se demuestra que sea una parada de compilación; fue algo puntual. Una segunda ejecución con la caché caliente sigue pendiente. |
| 2026-12-23 20:03 (versión 0.3.103, **DX12 confirmado** en el registro del juego, nuevo controlador del concentrador 580.196.07) | mismo | **42,0 FPS de media** (6 877 fotogramas, máx. 85,8) | Mismo perfil por cada 10 s que la ejecución de 44,9 de las 12:57 (primeros 30 s: 56/46/50/34 FPS en ambas, así que la diferencia de "primera escena 30 frente a 60" no se reproduce); una parada adicional en el segundo 40-50 (12 FPS), muy probablemente compilación de tuberías con la caché fría tras el cambio de controlador. |
| 2026-12-23 tarde (versión 0.3.103, **DirectX 11 -> DXVK**, ventana + compositor en pantalla completa, nuevo controlador del concentrador 580.196.07) | escritorio Ryzen 5 1600X, 2,5 Gb/s, RTX 3090 Ti remota | **25 FPS de media** (3 823 fotogramas; CPU juego 71, CPU render 24, GPU 36 (temporizadores de GPU del juego, es decir, incluye latencia remota); limitado por GPU 2 %) | La ruta DX11 es peor que DX12 mediante el ICD (25 frente a 44), los mismos 25 FPS que el 2026-11-22; DX11 nativo es 75. Imagen correcta. La ejecución solo arrancó tras corregir el error de la marca de tubería maintenance5 (ver docs/measurements/2026-12-21-reinstall). |
| 2026-12-23 (versión 0.3.101, DX12) | mismo | **44 FPS de media** (6 940 fotogramas; CPU juego 63, CPU render 61, GPU 245; limitado por GPU 0 %) | Ligeramente por encima de los 41 del 2026-12-22; la primera escena supuestamente más lenta que en una ejecución anterior (no confirmado; sin cifras por escena). |
| 2026-12-22 (tras la reinstalación, versión 0.3.92, DX12, ventana + compositor en pantalla completa) | escritorio Ryzen 5 1600X, 2,5 Gb/s, RTX 3090 Ti remota | **41 FPS de media** (6 656 fotogramas; mín.: CPU juego 11, CPU render 24; limitado por GPU 0 %; CPU juego 62, CPU render 55, GPU 245 FPS de media; 95 %: CPU juego 45, CPU render 34, GPU 198 FPS) | una ejecución, captura de los resultados integrados; la GPU está inactiva (capaz de 245 FPS), así que el límite es la ruta de CPU del cliente (CPU render 55 FPS), 58 % del DX12 nativo de 71 FPS; ligeramente por debajo de 42,8-44,4 del 2026-11-22 (una ejecución cada uno, dispersión no medida) |
| 2026-12-22 (referencia nativa, modo DirectX 11, tras la reinstalación) | mismo escritorio, GTX 1080 Ti nativa, predefinido Alto, DX12 DESACTIVADO, pantalla completa | **75 FPS de media** (mín. 38 GPU, 11 904 fotogramas; limitado por GPU 41 %; CPU juego 110, CPU render 81, GPU 79 FPS de media) | captura de la pantalla de resultados integrada; el modo DX11 es ligeramente más rápido que DX12 en esta tarjeta |
| 2026-12-22 (referencia nativa, tras la reinstalación) | mismo escritorio, GTX 1080 Ti nativa, predefinido Alto, DX12 | **71 FPS de media** (mín. 36, 11 057 fotogramas; limitado por GPU 41 %; CPU juego 102, CPU render 77, GPU 75 FPS de media; 95 %: 42 ms GPU) | captura de la pantalla de resultados integrada; la ejecución remota (42,8-44,4 el 2026-11-22) fue aproximadamente el 60 % de esto; todavía no se ha vuelto a medir mediante el ICD en la nueva configuración |
| 2026-11-22 | escritorio Ryzen 5 1600X, 2,5 Gb/s, vsync desactivado | **42,8-44,4 FPS de media** (p50 21,4 ms, p99 43 ms, 0 fotogramas por encima de 200 ms), DX12 nativo en la GTX 1080 Ti: 74 | consultas de memoria dispersa en caché (35,1 -> 38,2), cinco formatos más de búfer de texel sintetizados localmente (42,8). Un perfil de CPU muestra el código propio del juego en ~46 %, el núcleo 22 %, nuestro controlador 16 %: la brecha con el nativo es sobre todo latencia y orden, no nuestro coste de CPU. Detalles: [`docs/measurements/2026-11-22-sottr/`](docs/measurements/2026-11-22-sottr/README.md) |
| 2026-11-22 (alternativa DX11) | mismo escritorio | **25 FPS de media** | DirectX 12 no arrancó: el controlador informó de que no había recursos dispersos (en mosaico) |

### Dying Light (parte 1, Epic, Proton, DirectX 11 -> DXVK, 1080p, sin benchmark integrado)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-22 | escritorio Ryzen 5 1600X, 2,5 Gb/s, vsync desactivado, límite de fotogramas desactivado, texturas/sombras/vegetación Alto | **interiores 54-57 FPS** sin paradas superiores a 100 ms (p99 de tiempo de fotograma 30-33 ms); **exteriores en la ciudad abierta unos 30 FPS** (23-39, p99 70-160 ms); escenas cinemáticas bloqueadas por el juego a 30 FPS | una ejecución manual, FPS del registro del controlador y de la superposición de DXVK; las primeras ejecuciones estaban limitadas por vsync y por el límite de fotogramas propio del juego (mesetas de 30/60 FPS). Detalles y capturas: [`docs/measurements/2026-11-22-dyinglight/`](docs/measurements/2026-11-22-dyinglight/README.md) |

### American Truck Simulator (Linux nativo, `-rdevice vk`)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-04 | portátil Ryzen 5 4500U, 1 Gb/s, H.264 | **68-72 FPS** en escenas ligeras (antes 3-45); escenas de cabina concurridas con espejos ~6 FPS | 1,8 M de asignaciones de conjuntos de descriptores por ejecución eran viajes de ida y vuelta síncronos (125 us cada uno, ~18 ms de un fotograma de 22 ms): ahora se responden localmente desde la contabilidad de grupos con un margen de seguridad y una auditoría síncrona periódica; se corrigió un límite del registro de manejadores del servidor (2^20) que mataba el juego tras ~1 M de conjuntos; [`docs/measurements/2026-11-04-ats`](docs/measurements/2026-11-04-ats/README.md) |

### Black Book (Heroic, Proton, DXVK)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-05 | portátil Ryzen 5 4500U, 1 Gb/s | **media 52,7 FPS, 60-63 durante la mayor parte de una sesión de 12 000 fotogramas** (5-10 FPS antes) | la memoria mapeada no cacheada se lee mediante una copia de GPU a RAM en lugar de lecturas BAR lentas; [`docs/measurements/2026-11-05-blackbook`](docs/measurements/2026-11-05-blackbook/README.md) |

### GravityMark 1.89 (Vulkan, 1280x720, 20 000 asteroides)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-05 | portátil Ryzen 5 4500U, 1 Gb/s | **30-36 FPS** (antes no arrancaba; 7-8 FPS al primer arranque) | un coste fijo de ~31 ms por fotograma en el lado del cliente, independiente del peso de la escena y de los fotogramas en vuelo; [`docs/measurements/2026-11-05-gravitymark`](docs/measurements/2026-11-05-gravitymark/README.md) |

### FurMark 2.11 (Vulkan, 1280x720)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-03 | portátil Ryzen 5 4500U, 1 Gb/s, H.264 | **~98 FPS**, latencia de fotograma ~29 ms (11 -> 21 -> 32 -> ~99 FPS durante ese día) | la primera ejecución fue de 11 FPS: el servidor comparaba toda la memoria mapeada después de cada espera de GPU (corregido: rangos + cargas en flujo) |

### Hamster Hunter (Unity, IL2CPP, `-force-vulkan`)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-03 | portátil Ryzen 5 4500U, 1 Gb/s, H.264 | **21-34 FPS** (7 antes), latencia de fotograma ~20 ms | lectura de memoria desde memoria lenta (de escritura combinada): 6,9 -> 1,2 ms por petición tras la corrección |

### vkQuake (Vulkan nativo, episodio shareware)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-06 | portátil Ryzen 5 4500U, 1 Gb/s | demo cronometrada de 6 237 fotogramas a **54 FPS** (34-77) | [`docs/measurements/2026-11-06-vkquake`](docs/measurements/2026-11-06-vkquake/README.md) |

### Khronos Vulkan-Samples (sin interfaz gráfica, 300 fotogramas cada uno)

| Fecha | Cliente | Resultado | Qué cambió / qué lo limita |
|---|---|---|---|
| 2026-11-06 | portátil Ryzen 5 4500U | **14 muestras pasan**, incluido **ray tracing** (`ray_tracing_basic`, `ray_tracing_extended`, `ray_tracing_position_fetch`, `ray_queries`, opt-in `GPU_ICD_RAYTRACING=1`), búfer de descriptores, mesh shading, push descriptors | fotogramas volcados y comprobados; [`docs/measurements/2026-11-06-vulkan-samples`](docs/measurements/2026-11-06-vulkan-samples/README.md) |

### vkcube (sintético, 650x718, compilación release, portátil cliente -> servidor A)

Cómo cambió cada paso de diseño la misma escena:

| Paso | Fotogramas/s | Notas |
|---|---|---|
| 1. Lectura síncrona de cada fotograma por la red | ~27 | 1,87 MB/fotograma, 7 viajes de ida y vuelta/fotograma, lectura 28,8 ms |
| 2. Fotogramas asíncronos en una segunda conexión, sin comprimir | 44 | la aplicación ya no espera la imagen |
| 3. + LZ4 | 46 | 62 KB/fotograma (30 veces más pequeño en esta escena plana) |
| 4. + present sin vsync (`mailbox`) | ~314 | present local 20,2 -> 1,2 ms por fotograma (FIFO esperaba al vsync) |

Comparativa de códecs de fotograma (por fotograma, `mailbox`):

| Códec | Tamaño | Recepción | Decodificación | Present |
|---|---|---|---|---|
| LZ4 (sin pérdida, predeterminado) | 62 KB | 0,1 ms | 1,0 ms | 1,2 ms |
| H.264 (NVENC -> VA-API) | 32 KB | 0,2 ms | 8,8 ms | 1,1 ms |

En un cable, la ruta LZ4 sin pérdida es más rápida; H.264 está pensado para enlaces más lentos. `vkcube` es una escena plana y simple, así que favorece a LZ4 y dice poco sobre juegos reales.

### Bloques de construcción

| Medición | Resultado |
|---|---|
| Envío + espera + lectura de 4 KiB en la GPU remota | 1,16 ms (mediana) |
| Codificación H.264 NVENC incl. copia host->GPU, 1920x1080 / 640x360 | 1,62 ms / 0,27 ms (mediana) |
| Decodificación H.264 VA-API + lectura + NV12->BGRA en la HD 520, 1920x1080 / 640x360 | 36,6 ms / 4,3 ms (mediana) |
| Copia host -> GPU de un fotograma 1080p (CUDA) | 0,41 ms (20 GB/s) |
| Sesiones que ven la tarjeta NVIDIA tras la corrección de descarga del cargador (40 clientes terminados + 20 normales) | 60 / 60 (antes: 10 / 50) |

### Concentrador de IA: DeepSeek V4.1 Flash mediante InferSSD (servidor A, un NVMe, contexto 16384, pensamiento desactivado)

| Configuración | Generación | Procesamiento de prompt |
|---|---|---|
| Archivos GGUF normales (referencia) | 3,37 tok/s | 5,7 tok/s |
| Paquete de expertos (redistribuido para el SSD) | 4,76 tok/s (+41 %) | 8,1 tok/s |
| Igual, mediante el concentrador | 4,66 tok/s | 8,0 tok/s |
| Prompt largo (4105 tokens) con 2 GB de margen de VRAM | 3,02 tok/s | 55,7 tok/s |

Aproximadamente la mitad del tiempo restante por token es espera a la única unidad NVMe; los detalles y los callejones sin salida están en [`docs/OPTIMIZATION-inferssd.md`](docs/OPTIMIZATION-inferssd.md).
