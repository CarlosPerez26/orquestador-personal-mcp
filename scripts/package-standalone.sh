#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != "Linux" || "$(uname -m)" != "x86_64" ]]; then
  echo "Error: este script genera el paquete linux-x64 y debe ejecutarse en Linux x86_64 (actual: $(uname -s) $(uname -m))." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${ROOT_DIR}"

TARGET_DIR="dist/orquestador-personal-mcp-linux-x64"
ARCHIVE_PATH="dist/orquestador-personal-mcp-linux-x64.tar.gz"
CHECKSUM_PATH="dist/SHA256SUMS"

echo "==> [1/5] Limpiando artefactos previos de linux-x64..."
rm -rf "${TARGET_DIR}" "${ARCHIVE_PATH}" "${CHECKSUM_PATH}"

echo "==> [2/5] Compilando binario release con Cargo..."
cargo build --release --locked

echo "==> [3/5] Ensamblando paquete standalone mínimo (binario + README.md) en ${TARGET_DIR}..."
mkdir -p "${TARGET_DIR}"

cp target/release/orquestador-personal-mcp "${TARGET_DIR}/orquestador-personal-mcp"
chmod +x "${TARGET_DIR}/orquestador-personal-mcp"
cp README-STANDALONE.md "${TARGET_DIR}/README.md"

echo "==> [4/5] Creando archivo comprimido tar.gz..."
tar -czf "${ARCHIVE_PATH}" -C dist orquestador-personal-mcp-linux-x64

echo "==> [5/5] Generando checksum SHA-256..."
(cd dist && sha256sum orquestador-personal-mcp-linux-x64.tar.gz > SHA256SUMS)

echo "Paquete Linux ensamblado en ${ARCHIVE_PATH}"
