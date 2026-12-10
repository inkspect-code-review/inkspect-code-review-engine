#!/usr/bin/env bash
# Exercise real tag behavior against a disposable local remote. gh is a recording stub.
set -euo pipefail
script="$(cd "$(dirname "$0")" && pwd)/publish-release.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
git init -q --bare "$tmp/origin"
git init -q -b main "$tmp/work"
cd "$tmp/work"
git config user.name Fixture
git config user.email fixture@example.invalid
git remote add origin "$tmp/origin"
mkdir src "$tmp/bin"
cat > "$tmp/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -eu
case "$2" in
  view) test -f "$RELEASE" && echo false ;;
  create)
    test "$4" = --verify-tag
    test "$5" = --title
    test "$6" = "$3"
    echo "$3" >> "$RELEASE" ;;
  *) exit 2 ;;
esac
STUB
chmod +x "$tmp/bin/gh"
export PATH="$tmp/bin:$PATH" RELEASE="$tmp/published"
printf '[package]\nversion = "1.2.3"\n' > Cargo.toml
echo first > src/lib.rs
git add Cargo.toml src/lib.rs
git commit -qm first
export GITHUB_SHA
GITHUB_SHA=$(git rev-parse HEAD)
bash "$script"
test "$(git --git-dir="$tmp/origin" rev-parse refs/tags/v1.2.3)" = "$GITHUB_SHA"
git fetch -q origin --tags
bash "$script"
echo documentation > README.md
git add README.md
git commit -qm docs
GITHUB_SHA=$(git rev-parse HEAD)
bash "$script"
test "$(cat "$RELEASE")" = v1.2.3
echo second > src/lib.rs
git commit -qam changed
GITHUB_SHA=$(git rev-parse HEAD)
if bash "$script"; then echo 'Accepted changed engine inputs under an existing tag' >&2; exit 1; fi
