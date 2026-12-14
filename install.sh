#!/usr/bin/env bash
set -euo pipefail

REPO="raydenhui/antigravity-firstping"
BIN_NAME="antigravity-firstping"
INSTALL_DIR="${HOME}/.local/bin"
VERSION="latest"
FROM_SOURCE=0
DRY_RUN=0

usage() {
  cat <<EOF
Usage: install.sh [--dir PATH] [--version TAG] [--from-source] [--dry-run]
Installs ${BIN_NAME} to ~/.local/bin (no sudo required).
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir) INSTALL_DIR="${2:?--dir requires a path}"; shift 2 ;;
    --version) VERSION="${2:?--version requires a tag}"; shift 2 ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

OS="$(uname -s)"
if [[ "${OS}" != "Linux" ]]; then
  echo "Unsupported OS '${OS}'. Linux is supported now; macOS and Windows are planned." >&2
  exit 1
fi

case "$(uname -m)" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) echo "Unsupported CPU architecture '$(uname -m)'." >&2; exit 1 ;;
esac

echo "Target: ${INSTALL_DIR}/${BIN_NAME} (Linux/${ARCH}, version=${VERSION})"
if [[ "${DRY_RUN}" -eq 1 ]]; then
  echo "[dry-run] Would install ${BIN_NAME} without modifying disk."
  exit 0
fi

mkdir -p "${INSTALL_DIR}"

install_from_source() {
  if [[ -d "${HOME}/.cargo/bin" ]] && [[ ":${PATH}:" != *":${HOME}/.cargo/bin:"* ]]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
  fi
  command -v cargo >/dev/null 2>&1 || { echo "Error: cargo not found to build from source." >&2; exit 1; }
  local src_dir="" cleanup_dir=""
  if [[ -f "./Cargo.toml" ]] && grep -q 'name = "antigravity-firstping"' ./Cargo.toml; then
    src_dir="."
  else
    command -v git >/dev/null 2>&1 || { echo "Error: git required to clone ${REPO}." >&2; exit 1; }
    cleanup_dir="$(mktemp -d)"
    src_dir="${cleanup_dir}/repo"
    git clone --depth 1 "https://github.com/${REPO}.git" "${src_dir}"
  fi
  echo "Building release binary from source..."
  (cd "${src_dir}" && cargo build --release --locked)
  install -m 0755 "${src_dir}/target/release/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
  if [[ -n "${cleanup_dir}" ]]; then
    rm -rf "${cleanup_dir}"
  fi
}

install_from_release() {
  command -v curl >/dev/null 2>&1 || return 1
  (
    local tmp dl_base tag_url sum_url tarball
    tmp="$(mktemp -d)"
    trap 'rm -rf "${tmp}"' EXIT
    if [[ "${VERSION}" == "latest" ]]; then
      dl_base="https://github.com/${REPO}/releases/latest/download"
      sum_url="${dl_base}/SHA256SUMS.txt"
      curl -fsSL "${sum_url}" -o "${tmp}/SHA256SUMS.txt" || exit 1
      tarball="$(awk "/linux-${ARCH}\\.tar\\.gz\$/ {print \$2; exit}" "${tmp}/SHA256SUMS.txt")"
      [[ -n "${tarball}" ]] || exit 1
      tag_url="${dl_base}/${tarball}"
    else
      dl_base="https://github.com/${REPO}/releases/download/${VERSION}"
      tarball="${BIN_NAME}-${VERSION}-linux-${ARCH}.tar.gz"
      sum_url="${dl_base}/SHA256SUMS.txt"
      tag_url="${dl_base}/${tarball}"
      curl -fsSL "${sum_url}" -o "${tmp}/SHA256SUMS.txt" || exit 1
    fi
    echo "Downloading ${tarball}..."
    curl -fsSL "${tag_url}" -o "${tmp}/${tarball}" || exit 1
    (cd "${tmp}" && grep " ${tarball}\$" SHA256SUMS.txt | sha256sum -c -)
    tar -C "${tmp}" -xzf "${tmp}/${tarball}" "${BIN_NAME}"
    install -m 0755 "${tmp}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
  )
}

if [[ "${FROM_SOURCE}" -eq 1 ]]; then
  install_from_source
elif ! install_from_release; then
  echo "No matching prebuilt release found; falling back to source build..."
  install_from_source
fi

echo "Installed: $("${INSTALL_DIR}/${BIN_NAME}" --version)"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Note: add '${INSTALL_DIR}' to your PATH (e.g. export PATH=\"${INSTALL_DIR}:\$PATH\")." ;;
esac
echo "Next steps: ${BIN_NAME} doctor -> ${BIN_NAME} login -> ${BIN_NAME} service install"
