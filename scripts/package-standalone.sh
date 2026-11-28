#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${ROOT_DIR}"

echo "==> [1/5] Limpiando distribuciones previas..."
rm -rf dist/

echo "==> [2/5] Compilando binario release con Cargo..."
cargo build --release --locked

TARGET_DIR="dist/orquestador-personal-mcp-linux-x64"
echo "==> [3/5] Ensamblando paquete standalone mínimo (binario + README.md) en ${TARGET_DIR}..."
mkdir -p "${TARGET_DIR}"

cp target/release/orquestador-personal-mcp "${TARGET_DIR}/orquestador-personal-mcp"
chmod +x "${TARGET_DIR}/orquestador-personal-mcp"
cp README-STANDALONE.md "${TARGET_DIR}/README.md"

echo "==> [4/5] Creando archivo comprimido tar.gz..."
tar -czf dist/orquestador-personal-mcp-linux-x64.tar.gz -C dist orquestador-personal-mcp-linux-x64

echo "==> [5/5] Generando checksum SHA-256..."
(cd dist && sha256sum orquestador-personal-mcp-linux-x64.tar.gz > SHA256SUMS)

echo "Paquete Linux ensamblado en dist/orquestador-personal-mcp-linux-x64.tar.gz"
