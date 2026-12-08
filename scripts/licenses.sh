#!/bin/sh
# Regenera THIRD_PARTY_LICENSES.md con las licencias de todas las dependencias.
# Ejecutar tras cambiar dependencias. Requiere cargo-about:
#   cargo install --locked cargo-about --features cli
set -eu
cd "$(dirname "$0")/.."
cargo about generate --locked -c about.toml -o THIRD_PARTY_LICENSES.md scripts/licenses.hbs
echo "THIRD_PARTY_LICENSES.md actualizado"
