> 🌐 [English version](../11-configuration.md)

# Configuración

Hay dos archivos de configuración. El del proyecto describe un repositorio; el
central describe esta máquina.

---

## 1. Config del proyecto — `.devctx/config.yaml`

Lo escribe `devctx init` (o `devctx projects add --init`) en la raíz del
repositorio. Se encuentra subiendo directorios desde donde estés, así que
funciona desde cualquier subdirectorio.

```yaml
project:
  name: miproy                 # el nombre por el que los agentes se refieren a él
  path: /home/tu/code/miproy   # raíz absoluta del repositorio
  group: ''                    # repos de un mismo producto que comparten memorias

state_dir: ''                  # vacío => .devctx/state/ dentro del repo
language: en                   # en | es — idioma de la UI y los resúmenes

embeddings:
  provider: local              # local | openai | voyage | custom
  model: minilm-l6             # clave del registro; ver docs/09
  model_dir: ''                # directorio de un modelo ONNX propio
  offline: auto                # auto | "true" | "false"

storage:
  db_path: ''                  # vacío => {state_dir}/index.duckdb
  hnsw: true                   # índice vectorial aproximado (requiere la extensión VSS)
  metric: cosine               # cosine | ip — ip exige vectores normalizados
  fts: false                   # índice BM25 de palabras clave (requiere la extensión FTS)

indexing:
  exclude: []                  # patrones estilo .gitignore; ver docs/13
  default_excludes: true       # rutas vendorizadas / generadas / de build; ver abajo
  include_build: false         # true => vuelve a indexar el /build/ de la raíz del repo
  branches: []                 # ramas rastreadas; vacío => la que esté en checkout

search:
  penalty:                     # cuánto se degrada cada tipo de archivo; 1.0 = nada
    test: 0.6
    doc: 0.6
    config: 0.6
  centrality_weight: 0         # peso de la centralidad en la búsqueda híbrida, 0-1; 0 = apagada (default)

reranking:
  enabled: false               # opt-in; ver docs/08 ADR-15 para las mediciones
  model: bge-base              # bge-base | bge-v2-m3 | jina-turbo | custom
  model_dir: ''                # tu propio cross-encoder ONNX
  pool: 100                    # candidatos que ve el cross-encoder

summarization:
  provider: extractive         # extractive | openai | noop
  require_local: true          # bloquea providers no locales
  target_tokens: 200
  model: gpt-4o-mini           # para providers de API
```

**Dónde acaba la base de datos.** Manda `storage.db_path`; luego
`{state_dir}/index.duckdb`; luego `.devctx/state/index.duckdb` bajo la ruta del
proyecto. `devctx init` deja ambos vacíos, así que el índice vive dentro del
repositorio — y escribe `.devctx/.gitignore` con `state/` para que no se
commitee. La config que hay al lado sí merece la pena trackearla.

### Excludes por defecto

Desde 0.9, una lista incorporada queda fuera del índice **aunque git la
trackee** (`indexing.default_excludes: true`):

| Patrón | Dónde aplica |
|---|---|
| `/build/`, `/target/` | solo en la **raíz del repositorio git** — `src/x/build/Builder.java` o un paquete Java llamado `target` son código |
| `node_modules/`, `dist/`, `vendor/`, `third_party/`, `bower_components/` | a cualquier profundidad (un monorepo emite un `dist/` por paquete) |
| `*.min.js`, `*.generated.*` | a cualquier profundidad |

Son patrones `.gitignore`, y se agregan **antes** de `indexing.exclude`, así que
una línea tuya puede anularlos. Opt-outs, del más angosto al más amplio:

```yaml
indexing:
  include_build: true            # vuelve solo /build/
  default_excludes: false        # toda la lista incorporada queda apagada
  exclude:
    - "!/target/"                # re-incluye el /target/ de la raíz
    - "target/"                  # o: excluir target/ a CUALQUIER profundidad (Maven multi-módulo)
```

Cambiar cualquiera de estos (o actualizar a este release) no fuerza un reindexado
completo: el siguiente `devctx index` **reconcilia** — borra los archivos que el
conjunto ahora excluye, agrega los trackeados que ya no excluye, no re-embebe nada
más, y registra cuántos archivos excluyó cada patrón (`the exclude set changed: N
indexed file(s) are now excluded (/build/: 3, …)`). Recordá que el servidor en
marcha se queda con la config con la que arrancó: primero `devctx serve --stop`
(§6).

`search.penalty` se explica en
[Búsqueda](03-conceptos-fundamentales/busqueda.md#tipo-de-archivo-y-penalización);
un factor mayor que `1.0` genera un aviso al cargar la config.
`search.centrality_weight` (solo búsqueda híbrida y `build_context`, nunca la
vectorial) se explica en
[Búsqueda](03-conceptos-fundamentales/busqueda.md#centralidad-solo-híbrida-opt-in);
un valor fuera de `[0, 1]`, o que no es un número, se acota y se avisa.

**Cambiar el modelo de embedding** cambia el ancho de los vectores, que queda
fijado al crear la base de datos. El indexado detecta el desajuste y reindexa
desde cero en vez de corromper el store.

## 2. Config central — `~/.config/devctx/config.yaml`

De toda la máquina. Se escribe con los valores por defecto la primera vez que
algo toca el store central. Referencia completa en
[El store central §6](12-store-central.md#6-configuración).

```yaml
memory:
  provider: local
  model: minilm-l6       # fija el espacio vectorial de la memoria global — una
                         # restricción, no un default: no puede variar por proyecto
defaults:                # lo que `projects add --init` escribe en un proyecto nuevo
  embeddings:
    provider: local
    model: minilm-l6
  reranking:
    enabled: false      # opt-in; ver ADR-15 para las mediciones
    model: bge-base
reindex:
  every_seconds: 0       # barrido en segundo plano; 0 = apagado
```

**Precedencia** para todo lo que ambos archivos pueden expresar:

```
.devctx/config.yaml  ›  defaults centrales  ›  defaults del binario
```

Los `defaults` centrales son un punto de partida, copiado a la config de un
proyecto al crearlo. Editarlos después no cambia los proyectos existentes — edita
la config del proyecto y luego `devctx projects refresh <nombre>` para actualizar
la copia del registro.

## 3. Variables de entorno

| Variable | Efecto |
|---|---|
| `DEVCTX_HOME` | Reubica el store central *y* la config bajo un único directorio. Sobre todo para tests y CI. |
| `DEVCTX_MODEL_CACHE` | Dónde se cachean los modelos descargados. Por defecto: `{dir de datos}/models`. |
| `DEVCTX_NO_AUTOSERVE` | Nunca levantar un servidor automáticamente; los comandos abren el store directamente. |
| `DEVCTX_API_TOKEN` | Token Bearer que exigen `serve` / `api` en todas las rutas salvo `/health`. |
| `DEVCTX_MODEL_DIR` | Directorio de un modelo ONNX propio. `embeddings.model_dir` manda sobre ella. |
| `DEVCTX_EMBED_ENDPOINT` | URL base para el provider de embeddings `custom`. |
| `DEVCTX_EMBED_DIMENSION` | Ancho de vector para el provider `custom`, que no está en el registro. |
| `DEVCTX_EMBED_MAX_CHARS` | Caracteres por texto que se le pasa al encoder. Default `4096`; `0` lo desactiva. Bajalo (ej. `2048`) en una máquina justa — ataca el relleno del lote, que es de donde viene el pico de memoria. |
| `DEVCTX_EMBED_BATCH_SIZE` | Textos por lote del encoder. Default `8` (era `32` antes de 0.8.5); los lotes corren uno tras otro, así que el pico de memoria escala con este valor. `0` o un valor no numérico vuelve al default. |
| `DEVCTX_DB_MEMORY_LIMIT` | Presupuesto de memoria de DuckDB por proceso, cualquier literal de tamaño de DuckDB. Default `2GB`. |
| `DEVCTX_DB_THREADS` | Hilos de trabajo de DuckDB. Default `4`. |
| `DEVCTX_NO_AUTO_COMPACT` | Nunca compactar sola después del `devctx index --full` que actualiza un índice 0.9; la compactación queda debida (`status` lo dice) hasta `devctx compact`. Sin terminal nunca corre sola de todos modos. |
| `DEVCTX_MODEL_IDLE_SECS` | Cuánto se mantiene cargado un modelo sin uso, en los servidores de proyecto y en el daemon central (que suelta su embedder y lo recarga en el siguiente `remember` / `recall`). Default `300`; `0` lo mantiene mientras viva el proceso. La adyacencia que cachea `repo_map` se suelta con el mismo plazo. |
| `DEVCTX_MODEL_STALL_SECS` | Segundos sin crecimiento de la caché de modelos antes de dar una descarga por atascada y fallar (el modelo queda rechazado hasta reiniciar el servidor). Default `120`; `0` desactiva la guardia. |
| `DEVCTX_INDEX_STALL_SECS` | Cuánto puede pasar una corrida de indexado sin llegar a un archivo nuevo y aun así evitar la salida por inactividad del servidor. Default `900`. |
| `DEVCTX_SHUTDOWN_GRACE_SECS` | Gracia que se da un servidor que se detiene antes de que el watchdog lo termine. Default y máximo `3` — solo se puede bajar, para que `serve --stop` nunca mande SIGKILL en mitad de un checkpoint. |
| `DEVCTX_VANISH_POLL_MS` | Cada cuánto verifica un servidor que su directorio de proyecto siga existiendo. Default `10000`. |
| `DEVCTX_MAX_OUTPUT_TOKENS` | Presupuesto de salida de las herramientas que responden listas o texto: un `read_file` completo sin rango de líneas, `search`, `search_project`, `recall`, `memory_context`, `plan_status`, `search_routes`, `memories_by_*`, `get_references`, `impact_analysis` (la mitad por dirección), `traverse` y `skeleton`, y el mayor `budget` que acepta `repo_map`; lo que no entra se cuenta en `omitted`. Default `8000`; `0` lo desactiva. Lo lee el proceso que responde: ponelo en el servidor (`devctx serve`), no solo en el cliente MCP. |
| `DEVCTX_DAEMON_TIMEOUT_SECS` | Cuánto espera una sesión MCP una llamada ruteada al servidor compartido antes de rendirse. Default `120`. `index_repo` queda en 1800 s fijos, porque indexar un repositorio grande puede tardar muchos minutos. |
| `DEVCTX_NO_UPDATE_CHECK` | Optar por no hacer la verificación de releases en segundo plano. |
| `DEVCTX_LANG` | Idioma del resumen agrupado de `--help` (`en` / `es`). |
| `OPENAI_API_KEY` / `VOYAGE_API_KEY` | Credenciales de los providers de embeddings por API. |

Se respetan `$XDG_DATA_HOME` y `$XDG_CONFIG_HOME` si están definidas.

### Del instalador

Estas las leen `install.sh` / `install.ps1`, no el binario — sirven antes de que
`devctx` exista.

| Variable | Efecto |
|---|---|
| `DEVCTX_BIN_DIR` | Dónde instalar. Default `~/.local/bin` (Linux/macOS), `%LOCALAPPDATA%\devctx\bin` (Windows). |
| `DEVCTX_VERSION` | Tag concreto a instalar. Sin ella, la última release. |
| `DEVCTX_REPO` | Repositorio del que bajar. Default `hector-manny/DevCtxEngine`; cámbialo para usar el tuyo. |

### Por qué existen los límites de la base

DuckDB por defecto toma el 80% de la memoria del sistema. Eso es correcto para
un proceso en una máquina y está mal acá, porque cada proyecto tiene su propio
store: tres servidores en una laptop de 16 GB son 38 GB de intención, y el OOM
killer del kernel llega mucho antes de que DuckDB sienta presión.

Peor: ese killer no elige al proceso glotón — elige el `oom_score` más alto, que
en una sesión systemd suele ser los servicios de escritorio del propio usuario.
El síntoma visible es un panel muerto y ventanas cerradas, no una consulta
lenta. Un presupuesto modesto por proceso cuesta un volcado a disco en las
consultas más grandes y compra una máquina que sigue usable.

`DEVCTX_UPDATE_AVAILABLE` también existe, pero la pone el CLI *para* sus propios
subprocesos, no vos.


## 4. Registrarlo en un cliente de IA

```bash
devctx mcp configure --client claude-code --scope project
devctx mcp configure --client cursor --scope global
devctx mcp configure --client claude-desktop --scope global
devctx mcp configure --client claude-code --remove
devctx mcp configure --client cursor --show      # imprime sin escribir
```

| Cliente | Ámbito proyecto | Ámbito global |
|---|---|---|
| `claude-code` | `.mcp.json` | `~/.claude.json` |
| `cursor` | `.cursor/mcp.json` | `~/.cursor/mcp.json` |
| `claude-desktop` | — | `claude_desktop_config.json` |

La entrada se escribe dentro de `mcpServers` junto a lo que ya hubiera.
`--env CLAVE=VALOR` (repetible) añade entradas de entorno.

Los archivos de ámbito proyecto caen dentro del repositorio — decide si los
quieres commitear antes de hacerlo.

## 5. Modo servidor

DuckDB permite un único proceso escritor por archivo, así que `devctx serve` pasa
a ser el dueño exclusivo del store de un proyecto y el resto de comandos enrutan
a él por HTTP — el CLI, la TUI, el tablero web y el MCP (que nunca abre la base
por sí mismo). Se levanta solo en el primer uso con `--idle 900` (15 minutos), y
escribe su stderr en `serve.log` junto a la base; los fallos de arranque citan el
final de ese archivo.

```bash
devctx serve                 # primer plano, este proyecto
devctx serve --idle 600      # sale tras 600 s sin requests (0 = nunca)
devctx serve --stop          # SIGTERM, espera la salida real; ver abajo
devctx serve --central       # el store central en su lugar; ver docs/12
DEVCTX_NO_AUTOSERVE=1 devctx search "…"    # abrir el store directamente
```

`--stop` solo señala a un proceso que pueda verificar que es el servidor devctx de
este proyecto (Linux: pidfd + `/proc`; macOS: `ps` + `lsof`; **Windows: no
soportado**), cancela un índice en curso, espera el checkpoint final (hasta 65 s
mientras un índice se desarma) y borra `serve.json` solo cuando el proceso ya no
está. Si otro proceso retiene la base, los comandos fallan en unos dos segundos
nombrando su PID. El ciclo de vida completo está en
[Integración MCP](03-conceptos-fundamentales/integracion-mcp.md#ciclo-de-vida-y-fiabilidad).

Como el servidor tiene el código cargado, **un binario recompilado no surte
efecto hasta reiniciar el servidor que está corriendo** — haz `devctx serve
--stop` antes de probar un cambio.

## 6. Cambiar la config con un servidor corriendo

**Un servidor vivo se queda con la config con la que arrancó.** `serve` recibe
un `ProjectConfig` por valor al iniciar y lo conserva mientras viva el proceso;
nadie vuelve a leer el archivo. Y como `devctx index` rutea a ese servidor,
editar `.devctx/config.yaml` y reindexar **no hace nada, y no avisa nada** — la
corrida termina bien, con los valores viejos.

Medido en un repositorio real: agregar dos dumps SQL generados a
`indexing.exclude` y reindexar dio cifras idénticas al byte (216 archivos, 3,253
chunks). Parando el servidor primero, la misma corrida dio 214 archivos y 2,002
chunks — 1,251 chunks de ruido menos, y ni un símbolo perdido, porque los
archivos excluidos eran `INSERT` que no declaraban nada.

Entonces, después de editar la config:

```bash
devctx serve --stop     # hace checkpoint y sale
devctx index --full     # levanta un servidor nuevo que lee la config nueva
```

`devctx projects refresh <nombre>` actualiza la copia del **registro**. No
reinicia un servidor vivo, así que tampoco sirve acá.

## 7. Resumen rápido

| Quieres… | Haz |
|---|---|
| Cambiar el modelo de un proyecto | Edita `embeddings.model` y luego `devctx index --full` |
| Dejar archivos fuera del índice | `.gitignore`, o `indexing.exclude` para los que git trackea |
| Sacar el índice del repositorio | Define `state_dir` (o `storage.db_path`) |
| Mover los modelos a otro disco | `DEVCTX_MODEL_CACHE` |
| Ver con qué está configurado un proyecto | `devctx projects show <nombre>` |
| Compartir una lección entre proyectos | `devctx remember … --scope global` |
