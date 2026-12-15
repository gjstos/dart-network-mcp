# Plano de migração Dart → Rust

Meta: substituir o servidor Dart inteiro por um binário Rust com paridade 100% de casos de uso e de borda. Só então a pasta `rust_migration/` vira a raiz do projeto.

## Estado do protótipo

Feito: cliente VM service, poll incremental, banco SQLCipher com blobs, 4 tools (`attach_vm`, `list_sessions`, `list_requests`, `get_request`), VM falso e bench (`bench/`).
Medido (10 apps, 4 KB): 18 MB e 7,8% CPU contra 121 MB e 13,6% do Dart. Detalhes em `bench/results.jsonl`.

## Decisões (fechadas na revisão)

1. **Formato do banco: SQLCipher nos dois lados.** Antes da virada o Dart passa a gravar com `PRAGMA cipher='sqlcipher'` e converte uma vez o banco ChaCha20 existente (`PRAGMA rekey`). O Rust (`bundled-sqlcipher`) abre o mesmo arquivo; ninguém perde histórico.
2. **Chave:** 256 bits no Keychain, Secret Service ou Credential Manager (crate `keyring`), fallback em arquivo 0600, override `DART_NETWORK_MCP_KEY_FILE`. O Rust lê a chave que o Dart já gravou (mesmo serviço e conta).
3. **Exports:** só os `dart_network_mcp_*` gerados pela ferramenta são varridos (24 h). Arquivos com nome dado pelo usuário (ex.: `checkout_limpo.har`) nunca são apagados automaticamente.
4. **`attach_vm`:** no Rust aceita só loopback (`127.0.0.1`, `localhost`, `::1`) por padrão; outro host exige flag explícita. Evita que um prompt malicioso faça o MCP conectar numa máquina remota. É a única divergência intencional do Dart.
5. **Binário único por SO:** `cargo` por alvo (macOS arm64/x64, Linux x64/arm64 musl, Windows x64), publicado em GitHub Releases; `install.sh` baixa, confere checksum e instala.
6. **Windows nativo:** `install.ps1` curto com o mesmo fluxo; o `install.sh` segue valendo para macOS, Linux, Git Bash e WSL.

## Upgrade e migração disparados pelo próprio binário

### `dart_network_mcp --upgrade`

Atualiza o binário instalado pela versão mais nova publicada nos Releases do GitHub do projeto.

1. Consulta o último release (HTTPS, repositório fixo no código, nunca vindo de config ou de argumento).
2. Se a versão for igual ou menor que a atual, diz "já está na última" e sai sem mudar nada.
3. Baixa o binário do SO e da arquitetura atuais e o `SHA256SUMS` do mesmo release; confere o checksum. Verificação de assinatura (minisign) é o alvo; sem ela, o checksum no mesmo release só protege contra download corrompido, não contra release comprometido, e isso fica dito na ajuda do comando.
4. Substitui o binário de forma atômica (grava ao lado, `rename`; no Windows, renomeia o em uso antes) e mantém o anterior como `.old` até o novo subir.
5. Não reinicia o cliente. O próximo proxy que conectar derruba o daemon antigo pelo handshake de `build` e sobe o novo; o aviso final pede para reconectar o MCP.
6. Só roda quando o usuário chama o comando. Nenhuma atualização automática, nenhum download em segundo plano.
7. Opcional: o daemon avisa no `daemon.log` e no retorno de `get_session` quando existe versão nova, sem baixar nada.

Requisitos para a troca Dart → Rust ser transparente: o proxy Rust fala o mesmo protocolo de `daemon.json` e de `shutdown` do Dart (para expulsar um daemon Dart ainda vivo), e o binário Rust é instalado no mesmo caminho e nome (`~/.local/bin/dart_network_mcp`), para o `~/.claude.json` de quem já usa continuar valendo.

### Verificação única de legado no start do daemon

Com instância única, só um processo roda isso, sem corrida entre instâncias. Logo depois de pegar o lock e abrir o banco, o daemon pergunta se existe dado gerado por versão anterior:

| Pergunta (barata) | Sim | Não |
|---|---|---|
| Banco em texto puro ou na cifra antiga? | converte para SQLCipher (rekey) | nada |
| Existe linha de `requests` com caminho que não começa com `blob:`? | migra para blobs e depois apaga os arquivos | nada |
| Existem arquivos em `<dados>/bodies/` sem linha apontando? | apaga (órfãos) | nada |

Se todas as respostas forem não, não faz nada além de uma consulta indexada e uma listagem de diretório. Um marcador (`PRAGMA user_version`) guarda a versão do formato já aplicada, então uma instalação nova ou já migrada nem passa pela varredura. A migração roda em segundo plano depois que o servidor já atende; o apagamento de cada arquivo só acontece depois do blob estar gravado e conferido. Progresso e totais vão para o `daemon.log`; falha num arquivo não trava os outros e é tentada de novo no próximo start.

## Migração de dados no upgrade (vale para todo usuário, automática)

Quem atualiza não faz nada manual. No primeiro start após o upgrade, o daemon migra e apaga sozinho, em segundo plano, sem bloquear o servidor:

| Estado antigo | O que acontece | Onde |
|---|---|---|
| Banco SQLite em texto puro | `PRAGMA rekey` cifra no lugar (já existe) | `SessionStore._openEncrypted` |
| Tabela `requests` com `raw_json` | recria a tabela com paths (já existe) | `_migrateRequestsIfNeeded` |
| Headers/bodies em arquivos de `bodies/` | copia para blobs cifrados, relê e confere, só então apaga o arquivo (novo) | `SessionStore.migrateLegacyFiles` |
| Arquivos órfãos em `bodies/` | apagados no fim da migração (novo) | idem |
| Exports `dart_network_mcp_*` com 24 h ou mais | apagados no sweep (já existe); exports com nome do usuário ficam | `sweepRetention` |
| Retenção acima de 7 dias | limitada a 7 uma vez, via `user_version` (já existe) | `SessionStore.open` |

Garantias: idempotente, retomável após crash (cada lote é uma transação; o arquivo só some depois do commit), nunca apaga fora de `<dados>/bodies/`, falha de um arquivo não trava os outros, progresso e totais em `daemon.log`. O Rust repete a mesma lista com os mesmos testes.

## Paridade a cobrir

Tools (11): `attach_vm`, `list_sessions`, `get_session`, `list_requests`, `get_request` (com chunks de body), `get_curl`, `export_har`, `export_devtools_json`, `delete_session`, `get_retention`, `set_retention`.
Comportamentos: instância única (lock + `daemon.json` + handshake com token + troca de build), idle exit, descoberta de DTD, reattach de sessões vivas após restart, retenção e sweep de exports, exports 0600 e streaming, tratamento de isolates novos (eventos `Isolate`), in-flight timeout de 10 min, `isSettled`, retry de body indisponível, canonicalização de URI do VM, merge de config MCP no install, skill instalada.

## Fases

1. **Núcleo** (feito no protótipo): VM client, store, poll.
2. **Bytes de ponta a ponta:** `getHttpProfileRequest` deserializado direto em `Vec<u8>`; JSON só na saída (`get_request`, curl, HAR). Re-medir o caso de 10 apps com 64 KB e um de 5 MB.
3. **Daemon e proxy:** lock exclusivo, `daemon.json`, handshake e `shutdown` compatíveis com o Dart, idle exit, proxy mínimo (alvo ~2 MB por janela), verificação de legado no start.
4. **Tools restantes, retenção, DTD, eventos de isolate, exports em stream.**
5. **Migração e upgrade:** conversão do banco para SQLCipher no Dart (decisão 1), `migrateLegacyFiles` equivalente, teste de upgrade a partir de um diretório de dados legado real (cópia).
6. **Distribuição:** CI com matriz de SO, releases com `SHA256SUMS` (e assinatura), `install.sh`/`install.ps1`, comando `--upgrade`, `docs/mcp.md` e skill.
7. **Teste de paridade:** reescrever a suíte de 175 testes como contratos (regra de dois agentes: tester sem ler a implementação, dev sem editar asserções), rodar o bench contra o Dart e comparar.

## Critério de aceite: exclusividade do Rust

Com o MCP Rust rodando, nenhum processo do MCP Dart pode estar rodando. Se ao instalar ou disparar existir algum, ele é morto e substituído pelo Rust.

**Como o Rust identifica e remove o Dart**
1. O instalador (`install.sh`, `install.ps1`, `--upgrade`) termina chamando `dart_network_mcp --takeover`, e o primeiro start do daemon Rust executa o mesmo passo. O comando só sai com código 0 quando não sobrou nenhum processo legado.
2. **Daemon Dart registrado:** lê o `daemon.json`; se o `build` não for do Rust (o Rust grava um campo `runtime: "rust"`, que o Dart não tem), manda `shutdown` com o token e espera até 10 s. Assim o Dart fecha a transação do SQLite e solta o lock.
3. **Daemon ou proxy Dart que sobrar** (outro diretório de dados, `daemon.json` apagado, processo preso): varre os processos cujo executável é o binário instalado ou o caminho antigo e que não são o Rust; manda SIGTERM, espera 5 s e usa SIGKILL (Windows: `taskkill`, depois `/F`).
4. **Segurança do kill:** antes de matar, confere que o executável do PID é o binário do MCP (caminho e nome), para nunca atingir um PID reaproveitado por outro programa. Só mata processos do mesmo usuário.
5. **Reverso:** um proxy Dart antigo que ainda exista não pode derrubar o daemon Rust pelo handshake de `build`. O Rust só aceita `shutdown` de quem declara `runtime: "rust"`; o pedido do Dart é ignorado e ele expira sem subir daemon nenhum. Como o binário novo ocupa o mesmo caminho, um novo proxy Dart só nasceria de outra cópia do Dart (`dart run`, outra instalação).

**Testes de aceite**
- Com um daemon Dart vivo, instalar/disparar o Rust: em até 10 s o PID do Dart some, `daemon.json` pertence ao Rust e há um único listener.
- Daemon Dart fora do `daemon.json` (outro diretório de dados): também é encerrado.
- Daemon Dart no meio de escrita: sai pelo `shutdown`, o banco abre depois sem erro (SIGKILL só após o timeout).
- PID reaproveitado por outro programa: não é morto.
- Proxy Dart antigo conectando no daemon Rust: não o derruba e não sobe um segundo daemon.
- Depois de qualquer um dos cenários, a varredura de processos do MCP mostra só processos Rust.
- Um cliente Dart conectado perde a sessão; o aviso final do instalador diz para reconectar o MCP no Claude.

## Critério de substituição

Só trocar a raiz quando: todos os contratos da fase 7 e os testes de exclusividade acima passam; o bench não regride contra o Dart em nenhum cenário; a ingestão do Rust iguala a do Dart (hoje fica ~1% abaixo, a investigar); o upgrade a partir de dados legados passa nos três SO; o `install.sh` instala do zero em macOS, Linux e Windows (Git Bash) com a máquina limpa.

## Riscos

- Não existe cliente `vm_service` em Rust; o protocolo usado é pequeno, mas é código nosso para manter.
- Backends de chave em Linux e Windows ainda sem teste real.
- A diferença de ingestão de ~1% no bench pode ser bug do poll do Rust.
