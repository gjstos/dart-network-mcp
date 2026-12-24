# dart-network-mcp

Servidor MCP que faz attach em VMs Dart já em execução e expõe o tráfego HTTP capturado pelo HTTP profile da VM. Cada sessão é identificada pela URI da VM — essa URI é a chave usada em todas as tools de tráfego.

## Alvos

iOS, Android e desktop usam o mesmo fluxo de attach. A URI da VM (`vmUri`) é a chave da sessão.

A descoberta acha os Dart Tooling Daemons (DTD) do IDE e do `flutter run` pelos servidores DevTools (`/api/getDtdUri`, portas 9100+), pelos arquivos em `Dart/dtd` e por `DTD_URI`, e anexa sessões sozinha — em geral **não** é preciso `attach_vm`. Esse tool continua como fallback se a descoberta não pegar a VM.

Se a VM não expõe o profiler HTTP de `dart:io`, a sessão permanece `live`, mas as tools de tráfego respondem com o erro `http_profile_unavailable` (por exemplo em alguns alvos como Flutter web).

## Dados sensíveis

Tudo que o MCP grava (sessões, URLs, headers e bodies completos) fica **cifrado** dentro de `network.sqlite` (SQLite3MultipleCiphers no formato SQLCipher 4, compatível com ferramentas SQLCipher, chave raw de 256 bits), sem mascarar nada: só o MCP lê. A chave (256 bits, aleatória) fica no Keychain do macOS ou no `secret-tool`; se o SO não oferecer, cai em `~/.config/dart-network-mcp/key` (0600, fora do diretório de dados). Sem a chave o arquivo não abre, e o MCP se recusa a criar uma nova por cima. Um banco antigo sem cifra ganha uma chave e é cifrado na abertura. Os exports (HAR e DevTools JSON) são a única cópia em texto puro: ficam 0600 e são apagados após 24h. Retenção padrão: 7 dias.

O diretório de dados do servidor é criado com permissões restritas ao usuário (por exemplo `chmod 700` no Unix).

## Instalação

```bash
git clone https://github.com/gjstos/dart-network-mcp.git
cd dart-network-mcp
./install.sh --claude          # ou --cursor, ou os dois
```

Pelo menos uma flag (`--claude` ou `--cursor`) é obrigatória. O script compila o servidor (`cargo build --release`) para `~/.local/bin/dart_network_mcp`, registra no cliente e instala a skill. Não há release: a distribuição é o próprio clone.

`--fresh` limpa antes de instalar: tira `dart-network-mcp` e `dart-vm-mcp` do Claude e do Cursor, remove a skill dos dois e apaga o diretório de dados.

Requisitos (instalação a partir do código-fonte): Rust (rustup) e `python3`. O SQLCipher é compilado junto (vendorizado), sem rede além do `cargo`. Não precisa de Docker nem de Dart SDK. Variável: `DART_NETWORK_MCP_BIN_DIR` (destino do binário).

Atualizar: `dart_network_mcp --upgrade` (= `git pull --ff-only` no clone + `cargo build --release` + troca do binário + `--takeover`); os clientes abertos se reconectam sozinhos. `--check-update` diz se o binário instalado está atrás do remoto. Binário copiado para fora do clone não consegue se atualizar sozinho. Se o MCP em Dart ainda estiver instalado, o `install.sh` e o `--upgrade` o encerram (`--takeover`).

### Atualização pelo agente

O daemon consulta o remoto ao subir e a cada 6 h. Havendo commits novos, o MCP avisa o agente ao conectar e na próxima resposta de tool (uma vez por conexão). O agente deve perguntar a você e, com o seu ok, chamar `update_mcp`, que faz o mesmo que `--upgrade`. Se o build falhar, a versão instalada continua no lugar. A atualização baixa e executa código da branch do clone; por isso nunca começa sozinha.

No macOS, um item do Keychain pertence ao build que o gravou. No upgrade, o binário antigo entrega a chave ao novo, então não aparece pedido de senha. A exceção é a primeira atualização a partir de uma versão sem esse recurso: o macOS pode pedir autorização uma vez ("Sempre Permitir").

## Instância única

`dart_network_mcp` é só um proxy stdio fino. Todos os clientes (várias sessões do Claude, Cursor...) falam com **um único processo** em segundo plano (o daemon), que guarda o banco, as sessões de VM e a descoberta de DTD. O primeiro cliente sobe o daemon; os seguintes reaproveitam o que já está de pé (`<dados>/daemon.json`, só 0600, porta em loopback com token). Um lock de arquivo garante que nunca existam dois, e o daemon encerra sozinho 30 s depois do último cliente sair. Log em `<dados>/daemon.log`. Um daemon de um build antigo é trocado automaticamente. Se o daemon é trocado ou cai, o proxy se reconecta sozinho; chamadas em andamento voltam com o erro `-32000` e podem ser repetidas.

## Tools MCP

Documentação completa (fluxo, shapes JSON, erros, bodies): [docs/mcp.md](docs/mcp.md).

| Tool                   | Parâmetros principais                                                                            | O que faz                                                                      |
| ---------------------- | ------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------ |
| `list_sessions`        | `state`: `live` (padrão), `history` ou `all`                                                     | Lista sessões conhecidas.                                                      |
| `get_session`          | `vmUri`                                                                                          | Detalhes de uma sessão (app, URI, isolates, estado, profiler disponível).      |
| `attach_vm`            | `uri`                                                                                            | Attach manual à VM (HTTP ou WebSocket).                                        |
| `list_requests`        | `vmUri`, `includeHistory` (padrão `false`), `limit`, `offset`, `method`, `status`, `urlContains` | Lista o call: método, URI, status, `durationMs` e sizes. Sem body e sem headers. |
| `get_request`          | `vmUri`, `requestId`, `startTime` (opcional), `includeHistory`                                   | O mesmo call com headers, isolate, tamanhos e body (teto de 100000 caracteres). |
| `get_curl`             | `vmUri`, `requests: [{requestId, startTime?}]` (máx. 50), `includeHistory`, `includeBody`, `includeHeaders`, `dropNoiseHeaders`, `multiline` | Um curl por request no estilo "Copy as cURL (bash)" do Chrome (completo por padrão), mais `errors` por item. |
| `export_har`           | `vmUri`, `includeHistory`                                                                        | Exporta HAR para o diretório de dados e devolve `path`, contagem e tamanho.     |
| `export_devtools_json` | `vmUri`, `includeHistory`                                                                        | Exporta snapshot offline compatível com DevTools; mesmos metadados de retorno.  |
| `delete_session`       | `vmUri`                                                                                          | Desconecta se `live` e apaga sessão, requests, headers/bodies e exports.       |
| `get_retention`        | (nenhum)                                                                                         | Devolve `{ "retentionDays": <days> }`. Padrão 7.                               |
| `set_retention`        | `days` (inteiro ≥ 1)                                                                             | Grava o prazo e varre sessões `history` expiradas, inclusive exports.           |
| `update_mcp`           | `userApproved`: `true`                                                                           | Atualiza e reinicia o MCP, só depois do ok do usuário.                         |

## Sessões `live` e `history`

Por padrão, as tools de tráfego consideram apenas sessões `live` (`includeHistory` default `false`).

Quando o app encerra ou a VM cai, a sessão passa a `history`: o tráfego gravado antes do crash continua no SQLite, mas **não** é devolvido sem `includeHistory=true`. Nesse caso, a tool responde `history_requires_flag` e **não** inclui requests no JSON.

Com `includeHistory=true` numa sessão ainda `live`, a flag é **ignorada** — a resposta permanece `live` e só tráfego ao vivo entra na operação.
