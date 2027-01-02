#!/usr/bin/env sh
# Yggdryl Cross-Platform Installer (macOS, Linux & WSL)
#
# Quick install:
#   curl -fsSL https://platob.github.io/yggdryl/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/Platob/yggdryl/main/install.sh | sh
#
# Options:
#   --version <tag>     Install a specific release tag (e.g. v0.1.0, default: latest)
#   --dir <path>        Installation prefix (default: $YGGDRYL_INSTALL_DIR or ~/.yggdryl)
#   --from-source       Build from local repo checkout (if present) or git clone
#   --wasm-only         When building from source, build yggdryl-wasm + Node CLI (skip native daemon)
#   --no-modify-path    Do not append ~/.yggdryl/bin to shell profile files
#   --no-verify         Skip post-install `yggdryl --version` verification
#   --uninstall         Remove installed Yggdryl runtime, shims, and PATH entry
#   -h, --help          Show this help message

set -eu

REPO_SLUG="${YGGDRYL_REPO:-Platob/yggdryl}"
GITHUB_URL="https://github.com/${REPO_SLUG}"
INSTALL_DIR="${YGGDRYL_INSTALL_DIR:-${HOME}/.yggdryl}"
REQUESTED_VERSION="${YGGDRYL_VERSION:-latest}"
FROM_SOURCE=0
WASM_ONLY=0
MODIFY_PATH=1
VERIFY_INSTALL=1
UNINSTALL=0

if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
  C_RESET='\033[0m'
  C_CYAN='\033[1;36m'
  C_GREEN='\033[1;32m'
  C_YELLOW='\033[1;33m'
  C_RED='\033[1;31m'
  C_DIM='\033[2m'
else
  C_RESET=''
  C_CYAN=''
  C_GREEN=''
  C_YELLOW=''
  C_RED=''
  C_DIM=''
fi

info()  { printf "${C_CYAN}==>${C_RESET} %s\n" "$*"; }
ok()    { printf "${C_GREEN} ✓${C_RESET}  %s\n" "$*"; }
warn()  { printf "${C_YELLOW} !${C_RESET}  %s\n" "$*" >&2; }
err()   { printf "${C_RED} ✗${C_RESET}  %s\n" "$*" >&2; exit 1; }

print_help() {
  cat <<'EOF'
Yggdryl Installer (macOS, Linux & WSL)

Usage:
  install.sh [options]

Options:
  --version <tag>     Release version tag to install (default: latest)
  --dir <path>        Target installation directory (default: ~/.yggdryl)
  --from-source       Build directly from local checkout or GitHub main branch
  --wasm-only         Source build mode: build Rust WASM + Node CLI without C++ DuckDB daemon
  --no-modify-path    Do not modify ~/.bashrc, ~/.zshrc, ~/.profile, or fish config
  --no-verify         Skip post-install verification smoke check
  --uninstall         Uninstall Yggdryl binary shims and runtime bundle
  -h, --help          Display this help message
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      [ $# -ge 2 ] || err "--version requires a value"
      REQUESTED_VERSION="$2"
      shift 2
      ;;
    --dir)
      [ $# -ge 2 ] || err "--dir requires a path"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    --wasm-only)
      WASM_ONLY=1
      shift
      ;;
    --no-modify-path)
      MODIFY_PATH=0
      shift
      ;;
    --no-verify)
      VERIFY_INSTALL=0
      shift
      ;;
    --uninstall)
      UNINSTALL=1
      shift
      ;;
    -h|--help)
      print_help
      exit 0
      ;;
    *)
      err "Unknown option: $1 (run with --help for usage)"
      ;;
  esac
done

BIN_DIR="${INSTALL_DIR}/bin"
RUNTIME_DIR="${INSTALL_DIR}/runtime"

remove_path_entries() {
  for rc in "${HOME}/.bashrc" "${HOME}/.zshrc" "${HOME}/.profile" "${HOME}/.bash_profile" "${HOME}/.config/fish/config.fish"; do
    if [ -f "$rc" ] && grep -q "# >>> yggdryl initialize >>>" "$rc" 2>/dev/null; then
      tmp_rc="${rc}.yggdryl.tmp"
      awk '
        /# >>> yggdryl initialize >>>/ { skip=1; next }
        /# <<< yggdryl initialize <<</ { skip=0; next }
        !skip { print }
      ' "$rc" > "$tmp_rc" && mv "$tmp_rc" "$rc"
    fi
  done
}

if [ "$UNINSTALL" -eq 1 ]; then
  info "Uninstalling Yggdryl from ${INSTALL_DIR}..."
  if [ -x "${BIN_DIR}/yggdryl" ]; then
    "${BIN_DIR}/yggdryl" serve --stop >/dev/null 2>&1 || true
  fi
  rm -rf "${RUNTIME_DIR}" "${BIN_DIR}/yggdryl" "${BIN_DIR}/yggdryl-daemon"
  remove_path_entries
  ok "Yggdryl runtime and shims removed cleanly."
  exit 0
fi

detect_platform() {
  os_raw="$(uname -s)"
  arch_raw="$(uname -m)"

  case "$os_raw" in
    Linux*)  PLATFORM_OS="linux" ;;
    Darwin*) PLATFORM_OS="macos" ;;
    MINGW*|MSYS*|CYGWIN*)
      err "Detected Git Bash / MSYS on Windows. Please run PowerShell installer instead: irm https://platob.github.io/yggdryl/install.ps1 | iex"
      ;;
    *) err "Unsupported operating system: ${os_raw}" ;;
  esac

  # Detect Apple Silicon even when running under Rosetta 2 x86_64 shell
  if [ "$PLATFORM_OS" = "macos" ] && [ "$arch_raw" = "x86_64" ]; then
    if sysctl -n hw.optional.arm64 2>/dev/null | grep -q '1'; then
      arch_raw="arm64"
    fi
  fi

  case "$arch_raw" in
    x86_64|amd64)  PLATFORM_ARCH="x86_64" ;;
    aarch64|arm64) PLATFORM_ARCH="aarch64" ;;
    *) err "Unsupported CPU architecture: ${arch_raw}" ;;
  esac

  ARTIFACT_NAME="yggdryl-${PLATFORM_OS}-${PLATFORM_ARCH}"
}

ensure_node() {
  if ! command -v node >/dev/null 2>&1; then
    err "Node.js (>= 20.0.0) is required to run Yggdryl CLI. Install Node 20+ from https://nodejs.org/ and re-run."
  fi
  node_major="$(node -p 'process.versions.node.split(".")[0]' 2>/dev/null || echo 0)"
  if [ "${node_major:-0}" -lt 20 ]; then
    err "Found Node.js $(node -v), but Yggdryl requires Node.js >= 20.0.0."
  fi
}

download_file() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$dest" "$url"
  else
    err "Neither curl nor wget is installed."
  fi
}

verify_sha256_if_present() {
  archive_path="$1"
  sums_path="$2"
  expected_name="$3"
  [ -f "$sums_path" ] || return 0

  expected_hash="$(grep " ${expected_name}\$" "$sums_path" 2>/dev/null | awk '{print $1}' | head -n 1 || true)"
  if [ -z "$expected_hash" ]; then
    expected_hash="$(grep "${expected_name}" "$sums_path" 2>/dev/null | awk '{print $1}' | head -n 1 || true)"
  fi
  [ -n "$expected_hash" ] || return 0

  if command -v sha256sum >/dev/null 2>&1; then
    actual_hash="$(sha256sum "$archive_path" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual_hash="$(shasum -a 256 "$archive_path" | awk '{print $1}')"
  else
    return 0
  fi

  if [ "$actual_hash" != "$expected_hash" ]; then
    err "SHA-256 checksum mismatch for ${expected_name} (expected ${expected_hash}, got ${actual_hash})"
  fi
  ok "Verified SHA-256 checksum (${actual_hash})"
}

write_launcher_shim() {
  mkdir -p "$BIN_DIR"
  cat > "${BIN_DIR}/yggdryl" <<EOF
#!/usr/bin/env sh
set -eu
INSTALL_ROOT="${INSTALL_DIR}"
export YGGDRYL_WASM_PATH="\${YGGDRYL_WASM_PATH:-\${INSTALL_ROOT}/runtime/node/wasm/wasm/yggdryl_wasm.wasm}"
if [ -x "\${INSTALL_ROOT}/bin/yggdryl-daemon" ] && [ -z "\${YGGDRYL_DAEMON_BIN:-}" ]; then
  export YGGDRYL_DAEMON_BIN="\${INSTALL_ROOT}/bin/yggdryl-daemon"
fi
exec node "\${INSTALL_ROOT}/runtime/node/cli/dist/index.js" "\$@"
EOF
  chmod +x "${BIN_DIR}/yggdryl"
}

stage_from_built_workspace() {
  src_root="$1"
  info "Staging Yggdryl runtime into ${INSTALL_DIR}..."
  rm -rf "${RUNTIME_DIR}"
  mkdir -p "${BIN_DIR}" "${RUNTIME_DIR}/node/wasm" "${RUNTIME_DIR}/node/site" "${RUNTIME_DIR}/node/cli"

  cp "${src_root}/node/package.json" "${RUNTIME_DIR}/node/package.json"
  [ -f "${src_root}/node/package-lock.json" ] && cp "${src_root}/node/package-lock.json" "${RUNTIME_DIR}/node/package-lock.json"

  cp "${src_root}/node/wasm/package.json" "${RUNTIME_DIR}/node/wasm/"
  cp -R "${src_root}/node/wasm/dist" "${RUNTIME_DIR}/node/wasm/"
  cp -R "${src_root}/node/wasm/wasm" "${RUNTIME_DIR}/node/wasm/"

  cp "${src_root}/node/site/package.json" "${RUNTIME_DIR}/node/site/"
  cp -R "${src_root}/node/site/dist" "${RUNTIME_DIR}/node/site/"

  cp "${src_root}/node/cli/package.json" "${RUNTIME_DIR}/node/cli/"
  cp -R "${src_root}/node/cli/dist" "${RUNTIME_DIR}/node/cli/"

  # Install lean production runtime dependencies (@commander-js/extra-typings, commander)
  (
    cd "${RUNTIME_DIR}/node"
    npm install --omit=dev --no-audit --no-fund --silent >/dev/null 2>&1 || npm install --omit=dev --no-audit --no-fund
  )

  if [ -f "${src_root}/rust/target/release/yggdryl-daemon" ]; then
    cp "${src_root}/rust/target/release/yggdryl-daemon" "${BIN_DIR}/yggdryl-daemon"
    chmod +x "${BIN_DIR}/yggdryl-daemon"
  fi

  write_launcher_shim
}

try_install_from_release() {
  tmp_dl="$(mktemp -d 2>/dev/null || mktemp -d -t yggdryl-dl)"
  archive_file="${ARTIFACT_NAME}.tar.gz"
  if [ "$REQUESTED_VERSION" = "latest" ]; then
    base_dl="${GITHUB_URL}/releases/latest/download"
  else
    tag="$REQUESTED_VERSION"
    case "$tag" in v*) ;; *) tag="v${tag}" ;; esac
    base_dl="${GITHUB_URL}/releases/download/${tag}"
  fi

  info "Checking prebuilt GitHub Release (${ARTIFACT_NAME})..."
  if ! download_file "${base_dl}/${archive_file}" "${tmp_dl}/${archive_file}" 2>/dev/null; then
    rm -rf "$tmp_dl"
    return 1
  fi

  download_file "${base_dl}/SHA256SUMS.txt" "${tmp_dl}/SHA256SUMS.txt" 2>/dev/null || true
  verify_sha256_if_present "${tmp_dl}/${archive_file}" "${tmp_dl}/SHA256SUMS.txt" "${archive_file}"

  rm -rf "${RUNTIME_DIR}"
  mkdir -p "${BIN_DIR}" "${RUNTIME_DIR}"
  tar -xzf "${tmp_dl}/${archive_file}" -C "${tmp_dl}"

  if [ -f "${tmp_dl}/bin/yggdryl-daemon" ]; then
    cp "${tmp_dl}/bin/yggdryl-daemon" "${BIN_DIR}/yggdryl-daemon"
    chmod +x "${BIN_DIR}/yggdryl-daemon"
  fi

  if [ -d "${tmp_dl}/node" ]; then
    cp -R "${tmp_dl}/node" "${RUNTIME_DIR}/"
    if [ ! -d "${RUNTIME_DIR}/node/node_modules" ] && [ -f "${RUNTIME_DIR}/node/package.json" ]; then
      (cd "${RUNTIME_DIR}/node" && npm install --omit=dev --no-audit --no-fund --silent)
    fi
  fi

  rm -rf "$tmp_dl"
  write_launcher_shim
  ok "Installed prebuilt Yggdryl release bundle (${ARTIFACT_NAME})"
  return 0
}

install_from_source() {
  local_repo=""
  script_dir="$(CDPATH= cd -- "$(dirname -- "$0")" 2>/dev/null && pwd || pwd)"
  if [ -f "./rust/Cargo.toml" ] && [ -f "./node/package.json" ]; then
    local_repo="$(pwd)"
  elif [ -f "${script_dir}/rust/Cargo.toml" ] && [ -f "${script_dir}/node/package.json" ]; then
    local_repo="${script_dir}"
  fi

  cleanup_clone=""
  if [ -n "$local_repo" ]; then
    info "Using local Yggdryl repository at ${local_repo}"
    src_dir="$local_repo"
  else
    command -v git >/dev/null 2>&1 || err "git is required to clone Yggdryl source."
    cleanup_clone="$(mktemp -d 2>/dev/null || mktemp -d -t yggdryl-src)"
    info "Cloning ${GITHUB_URL}..."
    git clone --depth 1 "${GITHUB_URL}.git" "${cleanup_clone}/yggdryl"
    src_dir="${cleanup_clone}/yggdryl"
  fi

  need_wasm_build=1
  if [ -f "${src_dir}/node/wasm/wasm/yggdryl_wasm.wasm" ] || [ -f "${src_dir}/rust/target/wasm32-wasip1/release/yggdryl_wasm.wasm" ]; then
    need_wasm_build=0
  fi

  if [ "$need_wasm_build" -eq 1 ] || [ "$WASM_ONLY" -eq 0 ]; then
    if command -v cargo >/dev/null 2>&1; then
      if [ "$need_wasm_build" -eq 1 ]; then
        if command -v rustup >/dev/null 2>&1; then
          rustup target add wasm32-wasip1 >/dev/null 2>&1 || true
        fi
        info "Compiling yggdryl-wasm (wasm32-wasip1 --release)..."
        cargo build --manifest-path "${src_dir}/rust/Cargo.toml" -p yggdryl-wasm --target wasm32-wasip1 --release
      fi
      if [ "$WASM_ONLY" -eq 0 ] && [ ! -f "${src_dir}/rust/target/release/yggdryl-daemon" ]; then
        info "Compiling native yggdryl-daemon (--release)..."
        cargo build --manifest-path "${src_dir}/rust/Cargo.toml" -p yggdryl-daemon --release || warn "Native daemon build skipped; zero-daemon @yggdryl/wasm mode remains active."
      fi
    elif [ -f "${src_dir}/docs/assets/yggdryl_wasm.wasm.gz" ]; then
      info "Unpacking precompiled yggdryl_wasm.wasm from docs/assets/yggdryl_wasm.wasm.gz..."
      mkdir -p "${src_dir}/node/wasm/wasm"
      gzip -dc "${src_dir}/docs/assets/yggdryl_wasm.wasm.gz" > "${src_dir}/node/wasm/wasm/yggdryl_wasm.wasm"
    else
      err "Cargo (Rust toolchain) not found and precompiled WASM binary not present. Install Rust via https://rustup.rs/"
    fi
  fi

  info "Building /node workspace (@yggdryl/wasm, @yggdryl/site, yggdryl CLI)..."
  (
    cd "${src_dir}/node"
    npm install --no-audit --no-fund
    npm run build
  )

  stage_from_built_workspace "$src_dir"
  [ -n "$cleanup_clone" ] && rm -rf "$cleanup_clone"
  ok "Built and installed Yggdryl into ${INSTALL_DIR}"
}

configure_shell_path() {
  [ "$MODIFY_PATH" -eq 1 ] || return 0
  case ":${PATH}:" in
    *":${BIN_DIR}:"*) return 0 ;;
  esac

  block_sh="
# >>> yggdryl initialize >>>
export PATH=\"${BIN_DIR}:\$PATH\"
# <<< yggdryl initialize <<<"

  updated_any=0
  for rc in "${HOME}/.bashrc" "${HOME}/.zshrc" "${HOME}/.profile"; do
    if [ -f "$rc" ] || [ "$rc" = "${HOME}/.profile" ]; then
      touch "$rc"
      if ! grep -q "# >>> yggdryl initialize >>>" "$rc" 2>/dev/null; then
        printf "%s\n" "$block_sh" >> "$rc"
        updated_any=1
      fi
    fi
  done

  fish_cfg="${HOME}/.config/fish/config.fish"
  if [ -d "${HOME}/.config/fish" ]; then
    touch "$fish_cfg"
    if ! grep -q "# >>> yggdryl initialize >>>" "$fish_cfg" 2>/dev/null; then
      cat >> "$fish_cfg" <<EOF

# >>> yggdryl initialize >>>
fish_add_path "${BIN_DIR}"
# <<< yggdryl initialize <<<
EOF
      updated_any=1
    fi
  fi

  if [ "$updated_any" -eq 1 ]; then
    ok "Added ${BIN_DIR} to shell PATH profile"
  fi
}

printf "\n${C_CYAN}  Yggdryl Installer${C_RESET} ${C_DIM}(3-Tier Inference · UUIDv7 @A2A Agents · Arrow/DuckDB/Iceberg v3)${C_RESET}\n\n"
detect_platform
ensure_node

if [ "$FROM_SOURCE" -eq 1 ]; then
  install_from_source
else
  if ! try_install_from_release; then
    info "Prebuilt release archive not yet published for ${ARTIFACT_NAME}; building from source..."
    install_from_source
  fi
fi

configure_shell_path

if [ "$VERIFY_INSTALL" -eq 1 ]; then
  ver="$("${BIN_DIR}/yggdryl" --version)"
  ok "Verified yggdryl CLI v${ver}"
fi

printf "\n${C_GREEN}Yggdryl is installed!${C_RESET}\n"
printf "  Binary:   %s\n" "${BIN_DIR}/yggdryl"
printf "  Web App:  https://platob.github.io/yggdryl/\n\n"
printf "Next steps:\n"
printf "  1. Reload your shell (or run: ${C_CYAN}export PATH=\"%s:\$PATH\"${C_RESET})\n" "${BIN_DIR}"
printf "  2. Inspect hardware & top models: ${C_CYAN}yggdryl models recommend${C_RESET}\n"
printf "  3. Launch Web Workbench or TUI:   ${C_CYAN}yggdryl site --open${C_RESET}  |  ${C_CYAN}yggdryl tui${C_RESET}\n\n"
