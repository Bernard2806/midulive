#!/bin/sh
# Publica una versión nueva de Midulive.
#
#   ./scripts/release.sh 0.2.0      pone la versión, hace el commit «chore(release): v0.2.0» y lo sube
#   ./scripts/release.sh --dry-run  sólo compila y empaqueta la versión actual en dist/
#
# El commit de release dispara la GitHub Action de .github/workflows/release.yml:
# compila la app, crea la etiqueta v0.2.0 y publica la release con el zip, su
# SHA-256 y las notas sacadas de los commits desde la versión anterior.
set -eu
cd "$(dirname "$0")/.."

die() { echo "Error: $*" >&2; exit 1; }

case ${1:-} in
--dry-run) exec ./scripts/package.sh ;;
"" | -*) die "uso: ./scripts/release.sh X.Y.Z  o  ./scripts/release.sh --dry-run" ;;
esac
VERSION=$1
echo "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$' || die "versión no válida: $VERSION"
TAG="v$VERSION"

[ -z "$(git status --porcelain)" ] || die "hay cambios sin commit"
[ "$(git rev-parse --abbrev-ref HEAD)" = main ] || die "las releases salen de main"
git fetch --quiet --tags origin main
git merge-base --is-ancestor origin/main HEAD || die "main va por detrás de origin/main"
git rev-parse -q --verify "refs/tags/$TAG" >/dev/null && die "la versión $TAG ya está publicada"

CURRENT=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
if [ "$VERSION" != "$CURRENT" ]; then
	sed -i '' "1,/^version = /s/^version = \".*\"/version = \"$VERSION\"/" Cargo.toml
	cargo update --workspace --quiet
	git add Cargo.toml Cargo.lock
	git commit --quiet -m "chore(release): $TAG"
else
	# La versión ya está en Cargo.toml (la primera, o una que se subió a mano).
	git commit --quiet --allow-empty -m "chore(release): $TAG"
fi
git push --quiet origin main
echo "Commit de release subido: la Action publica $TAG en unos minutos."
echo "Síguela con: gh run watch \$(gh run list --workflow release.yml --limit 1 --json databaseId --jq '.[0].databaseId')"
