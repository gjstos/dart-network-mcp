#!/usr/bin/env bash
# Compila e instala o dart-network-mcp a partir deste checkout (macOS, Linux, Git Bash). Precisa de cargo e python3.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

INSTALL_CLAUDE=false
INSTALL_CURSOR=false
INSTALL_FRESH=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --claude) INSTALL_CLAUDE=true ;;
    --cursor) INSTALL_CURSOR=true ;;
    --fresh) INSTALL_FRESH=true ;;
    *)
      echo "Unknown flag: $1" >&2
      exit 2
      ;;
  esac
  shift
done

if ! $INSTALL_CLAUDE && ! $INSTALL_CURSOR; then
  echo "At least one of --claude or --cursor is required" >&2
  exit 1
fi

home="${HOME:-${USERPROFILE:-}}"
if [[ -z "$home" ]]; then
  echo "HOME or USERPROFILE is required" >&2
  exit 1
fi

command -v python3 >/dev/null 2>&1 || { echo "python3 is required" >&2; exit 1; }

is_windows_msys() {
  case "$(uname -s 2>/dev/null)" in
    MINGW* | MSYS* | CYGWIN*) return 0 ;;
    *) return 1 ;;
  esac
}

# Sem cargo, oferece o rustup oficial (só com confirmação; DNM_ASSUME_YES=1 aceita sem perguntar).
ensure_cargo() {
  [[ -f "$HOME/.cargo/env" ]] && . "$HOME/.cargo/env"
  command -v cargo >/dev/null 2>&1 && return 0
  echo "Rust (cargo) not found. It is required to build dart-network-mcp." >&2
  local ans=n
  if [[ "${DNM_ASSUME_YES:-}" == "1" ]]; then
    ans=y
  elif [[ -t 0 ]]; then
    read -r -p "Install Rust now via https://sh.rustup.rs? [y/N] " ans
  fi
  if [[ "$ans" != [yY]* ]]; then
    echo "Install it with: curl https://sh.rustup.rs -sSf | sh   (then re-run this script)" >&2
    return 1
  fi
  curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal || return 1
  . "$HOME/.cargo/env"
  if [[ "$(uname -s)" == "Darwin" ]] && ! xcode-select -p >/dev/null 2>&1; then
    echo "macOS also needs the Command Line Tools: run 'xcode-select --install' and re-run this script." >&2
    return 1
  fi
}

build_from_source() {
  local out="$1"
  ensure_cargo || return 1
  [[ -f "$SCRIPT_DIR/Cargo.toml" ]] || { echo "No Cargo.toml next to install.sh" >&2; return 1; }
  (cd "$SCRIPT_DIR" && cargo build --release)
  local target_dir="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}" ext=""
  is_windows_msys && ext=".exe"
  local built="$target_dir/release/dart_network_mcp$ext"
  [[ -f "$built" ]] || built="$target_dir/release/dnm$ext"
  cp "$built" "$out"
}

skill_name="dart-network-mcp"

fetch_skill() {
  cp "$SCRIPT_DIR/skills/$skill_name/SKILL.md" "$1"
}

install_skill() {
  local dest="$1/$skill_name"
  mkdir -p "$dest"
  cp "$tmp/SKILL.md" "$dest/SKILL.md"
}

# Merge seguro: mantém os outros servidores, troca o nosso e remove o nome legado dart-vm-mcp.
edit_config() {
  local mode="$1" target="$2" command_path="${3:-}"
  python3 -I - "$mode" "$target" "$command_path" <<'PY'
import json, os, sys

mode, target, command = sys.argv[1:4]
if mode == "strip" and not os.path.isfile(target):
    sys.exit(0)
config = {}
if os.path.isfile(target):
    with open(target) as f:
        config = json.load(f)
servers = config.get("mcpServers")
servers = dict(servers) if isinstance(servers, dict) else {}
servers.pop("dart-vm-mcp", None)
if mode == "strip":
    servers.pop("dart-network-mcp", None)
else:
    servers["dart-network-mcp"] = {"command": command, "args": []}
config["mcpServers"] = servers
os.makedirs(os.path.dirname(target) or ".", exist_ok=True)
with open(target, "w") as f:
    json.dump(config, f, indent=2)
PY
}

data_dir="${DART_NETWORK_MCP_DATA:-}"
if [[ -z "$data_dir" ]]; then
  if [[ -n "${LOCALAPPDATA:-}" ]]; then
    data_dir="$LOCALAPPDATA/dart-network-mcp"
  else
    data_dir="$home/.local/share/dart-network-mcp"
  fi
fi

fresh_clean_docker() {
  command -v docker >/dev/null 2>&1 || return 0
  docker mcp profile remove dart-network-mcp >/dev/null 2>&1 || true
  docker info >/dev/null 2>&1 || return 0
  local id image
  for id in $(docker ps -aq); do
    image="$(docker inspect -f '{{.Config.Image}}' "$id")"
    case "$image" in
      dart-network-mcp:local | dart-vm-mcp:local) docker rm -f "$id" >/dev/null ;;
    esac
  done
  docker rmi dart-network-mcp:local dart-vm-mcp:local >/dev/null 2>&1 || true
}

if $INSTALL_FRESH; then
  edit_config strip "$home/.claude.json"
  edit_config strip "$home/.cursor/mcp.json"
  rm -rf "$home/.claude/skills/$skill_name" "$home/.cursor/skills/$skill_name"
  for d in "$data_dir" "$(dirname "$data_dir")/dart-vm-mcp"; do
    case "$(basename "$d")" in dart-network-mcp | dart-vm-mcp) rm -rf "$d" ;; esac
  done
  rm -f "$home/.docker/mcp/catalogs/dart-network-mcp.yaml" "$home/.docker/mcp/catalogs/dart-vm-mcp.yaml"
  [[ -n "${DART_NETWORK_MCP_INSTALL_SKIP_DOCKER:-}" ]] || fresh_clean_docker
fi

bin_dir="${DART_NETWORK_MCP_BIN_DIR:-$home/.local/bin}"
bin_name="dart_network_mcp"
is_windows_msys && bin_name="dart_network_mcp.exe"
bin_path="$bin_dir/$bin_name"

tmp="$(mktemp -d "${TMPDIR:-/tmp}/dnm-install.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

# Tudo é preparado e conferido em $tmp antes de tocar no instalado.
staged="$tmp/$bin_name"
build_from_source "$staged"
chmod 755 "$staged"
fetch_skill "$tmp/SKILL.md" || exit 1

mkdir -p "$data_dir" "$bin_dir"
is_windows_msys || chmod 700 "$data_dir"

# Remove antes de copiar: o macOS mata binário assinado sobrescrito no mesmo inode.
rm -f "$bin_path"
cp "$staged" "$bin_path"

if $INSTALL_CLAUDE; then
  edit_config merge "$home/.claude.json" "$bin_path"
  install_skill "$home/.claude/skills"
fi
if $INSTALL_CURSOR; then
  edit_config merge "$home/.cursor/mcp.json" "$bin_path"
  install_skill "$home/.cursor/skills"
fi

# Garante que não sobra MCP legado (Dart) rodando; o daemon antigo é derrubado aqui.
if ! "$bin_path" --takeover; then
  echo "Installed, but '$bin_path --takeover' failed; run it manually." >&2
  exit 1
fi

echo "Installed $bin_path. Reconnect the MCP in Claude (e.g. /mcp) so it uses the new version."
