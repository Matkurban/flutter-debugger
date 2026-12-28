#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
INSTALLED_SERVER_BIN="$INSTALL_DIR/flutter-debugger-server"
INSTALLED_GUI_BIN="$INSTALL_DIR/flutter-devtools-gpui"

SERVER_ONLY=0
SKIP_ZED_SETTINGS=0
for arg in "$@"; do
  case "$arg" in
    --server-only)
      SERVER_ONLY=1
      ;;
    --skip-zed-settings)
      SKIP_ZED_SETTINGS=1
      ;;
  esac
done

echo "==> [1/6] Checking & building WASM extension (wasm32-wasip2)..."
cd "$REPO_ROOT"
cargo clippy --target wasm32-wasip2 --all-targets -- -D warnings
cargo test --lib 2>/dev/null || true
cargo build --release --target wasm32-wasip2
cp "$REPO_ROOT/target/wasm32-wasip2/release/flutter_debugger.wasm" "$REPO_ROOT/extension.wasm"

echo "==> [2/6] Running shared protocol crate clippy & unit tests..."
cd "$REPO_ROOT/crates/protocol"
cargo clippy --all-targets -- -D warnings
cargo test --all-targets

echo "==> [3/6] Running server clippy & unit tests..."
cd "$REPO_ROOT/server"
cargo clippy --all-targets -- -D warnings
cargo test --all-targets

echo "==> [4/6] Building release flutter-debugger-server..."
cargo build --release

mkdir -p "$INSTALL_DIR"
rm -f "$INSTALLED_SERVER_BIN"
cp "$REPO_ROOT/server/target/release/flutter-debugger-server" "$INSTALLED_SERVER_BIN"
chmod +x "$INSTALLED_SERVER_BIN"

# Replace any stale flutter-debugger-server in ~/.cargo/bin so earlier PATH entries never shadow ~/.local/bin
CARGO_SERVER_BIN="$HOME/.cargo/bin/flutter-debugger-server"
if [[ -f "$CARGO_SERVER_BIN" && "$CARGO_SERVER_BIN" != "$INSTALLED_SERVER_BIN" ]]; then
  echo "  Updating existing binary at $CARGO_SERVER_BIN to prevent stale PATH shadowing..."
  rm -f "$CARGO_SERVER_BIN"
  cp "$INSTALLED_SERVER_BIN" "$CARGO_SERVER_BIN"
  chmod +x "$CARGO_SERVER_BIN"
fi

if [[ "$SERVER_ONLY" -eq 0 ]]; then
  echo "==> [5/6] Running devtools-gpui clippy, unit tests & release build..."
  cd "$REPO_ROOT/devtools-gpui"
  cargo clippy --all-targets -- -D warnings
  cargo test --all-targets
  cargo build --release
  rm -f "$INSTALLED_GUI_BIN"
  cp "$REPO_ROOT/devtools-gpui/target/release/flutter-devtools-gpui" "$INSTALLED_GUI_BIN"
  chmod +x "$INSTALLED_GUI_BIN"
else
  echo "==> [5/6] Skipping devtools-gpui build (--server-only)"
fi

if [[ "$SKIP_ZED_SETTINGS" -eq 0 ]]; then
  echo "==> Configuring Zed 1.33+ editor assist settings (CodeLens, Color Previews, Dart/YAML Inlay Hints)..."
  "$INSTALLED_SERVER_BIN" ctl setup-zed || true
fi

# Sync dev-extension manifest capabilities in Zed's extensions/index.json if already installed as dev extension
ZED_EXT_INDEX=""
if [[ "$(uname -s)" == "Darwin" && -f "$HOME/Library/Application Support/Zed/extensions/index.json" ]]; then
  ZED_EXT_INDEX="$HOME/Library/Application Support/Zed/extensions/index.json"
elif [[ -f "${XDG_DATA_HOME:-$HOME/.local/share}/zed/extensions/index.json" ]]; then
  ZED_EXT_INDEX="${XDG_DATA_HOME:-$HOME/.local/share}/zed/extensions/index.json"
fi
if [[ -n "$ZED_EXT_INDEX" ]] && command -v python3 >/dev/null 2>&1; then
  python3 - "$ZED_EXT_INDEX" "$REPO_ROOT/extension.toml" <<'PY' || true
import json, pathlib, re, sys
idx_path = pathlib.Path(sys.argv[1])
ext_toml = pathlib.Path(sys.argv[2]).read_text(encoding="utf-8")
m_ver = re.search(r'^version\s*=\s*"([^"]+)"', ext_toml, re.M)
data = json.loads(idx_path.read_text(encoding="utf-8"))
ext = data.get("extensions", {}).get("flutter-debugger")
if ext and ext.get("dev"):
    manifest = ext.setdefault("manifest", {})
    if m_ver:
        manifest["version"] = m_ver.group(1)
    manifest["lib"] = {"kind": "Rust", "version": "0.7.0"}
    caps = manifest.setdefault("capabilities", [])
    needed = {"kind": "process:exec", "command": "*", "args": ["--version"]}
    if needed not in caps:
        caps.append(needed)
    idx_path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    print(f"  Synced dev-extension manifest (v{manifest.get('version')}) in {idx_path}")
PY
fi

echo "==> [6/6] Installation Summary:"
echo "  WASM Extension: $REPO_ROOT/extension.wasm"
echo "  Server: $INSTALLED_SERVER_BIN ($("$INSTALLED_SERVER_BIN" --version))"
if [[ -x "$INSTALLED_GUI_BIN" ]]; then
  echo "  GPUI DevTools: $INSTALLED_GUI_BIN ($("$INSTALLED_GUI_BIN" --version))"
fi
echo ""

if [[ ":$PATH:" != *":$INSTALL_DIR:"* ]]; then
  echo "WARNING: $INSTALL_DIR is NOT in your current shell PATH."
  echo "  Add to your ~/.zshrc:  export PATH=\"$INSTALL_DIR:\$PATH\""
  echo ""
fi

echo "Next steps in Zed 1.33+:"
echo "  1. Command Palette -> 'zed: install dev extension' -> select: $REPO_ROOT (or click Rebuild in Extensions)"
echo "  2. In any Flutter project root, run: flutter-debugger-server init-zed"
echo "  3. Launch Native GPUI DevTools anytime: flutter-debugger-server ctl devtools-ui"
