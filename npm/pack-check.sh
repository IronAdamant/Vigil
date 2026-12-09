#!/usr/bin/env bash
# Pack every npm package, then run the launchers against the local release
# binaries. Usage: from anywhere, after `cargo build --release --locked`.
# Linux has no npm package (Vigil supports macOS and 64-bit Windows), so
# there only the package versions are checked.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

os="$(uname -s)"
mach="$(uname -m)"
ext=""
id=""
case "$os" in
  Darwin)
    case "$mach" in
      x86_64) id=darwin-x64 ;;
      arm64) id=darwin-arm64 ;;
      *) echo "unsupported darwin $mach"; exit 1 ;;
    esac
    ;;
  MINGW*|MSYS*|CYGWIN*)
    id=windows-x64
    ext=".exe"
    ;;
esac

ver="$(grep -m 1 '^version = ' Cargo.toml | cut -d '"' -f 2)"
export VER="$ver"

node -e '
const fs = require("fs");
const pkg = JSON.parse(fs.readFileSync("npm/vigil/package.json", "utf8"));
if (pkg.dependencies && Object.keys(pkg.dependencies).length) throw new Error("dependencies");
const optional = Object.keys(pkg.optionalDependencies || {}).sort();
const expect = [
  "@iron_adamant/vigil-darwin-arm64",
  "@iron_adamant/vigil-darwin-x64",
  "@iron_adamant/vigil-windows-x64",
];
if (optional.join("\n") !== expect.join("\n")) throw new Error("optionalDependencies");
const ver = process.env.VER;
if (pkg.version !== ver) throw new Error("version: Cargo.toml " + ver + ", package.json " + pkg.version);
for (const name of expect) {
  if (pkg.optionalDependencies[name] !== ver) throw new Error("version of " + name + " in optionalDependencies");
  const dir = "npm/" + name.replace("@iron_adamant/", "");
  const plat = JSON.parse(fs.readFileSync(dir + "/package.json", "utf8"));
  if (plat.name !== name) throw new Error("name in " + dir);
  if (plat.version !== ver) throw new Error("version " + plat.version + " in " + dir);
}
'

if [ -z "$id" ]; then
  echo "npm versions ok (no npm package for $os $mach, nothing packed)"
  exit 0
fi

stage="$(mktemp -d)"
out="$(mktemp -d)"
work="$(mktemp -d)"
cleanup() { rm -rf "$stage" "$out" "$work"; }
trap cleanup EXIT

cp -a "$root/npm/." "$stage/"
pkg="vigil-${id}"
for stem in vigil vigil-mcp; do
  src="target/release/${stem}${ext}"
  if [ ! -f "$src" ]; then
    echo "missing $src. Run: cargo build --release --locked"
    exit 1
  fi
  cp "$src" "$stage/$pkg/${stem}${ext}"
  if [ -z "$ext" ]; then
    chmod +x "$stage/$pkg/${stem}${ext}"
  fi
done

shopt -s nullglob
dirs=("$stage"/vigil "$stage"/vigil-*)
if [ "${#dirs[@]}" -ne 4 ]; then
  echo "expected 4 npm packages, found ${#dirs[@]}"
  exit 1
fi
for dir in "${dirs[@]}"; do
  npm pack --quiet --pack-destination "$out" "$dir" >/dev/null
done

main_tgz="$out/iron_adamant-vigil-${ver}.tgz"
plat_tgz="$out/iron_adamant-${pkg}-${ver}.tgz"
test -f "$main_tgz"
test -f "$plat_tgz"
main_list="$(tar -tzf "$main_tgz")"
plat_list="$(tar -tzf "$plat_tgz")"
[[ "$main_list" == *"package/bin/vigil.js"* ]]
[[ "$main_list" == *"package/bin/vigil-mcp.js"* ]]
[[ "$plat_list" == *"package/vigil${ext}"* ]]
[[ "$plat_list" == *"package/vigil-mcp${ext}"* ]]

mkdir -p "$work/node_modules/@iron_adamant"
tar -xzf "$main_tgz" -C "$work/node_modules/@iron_adamant"
mv "$work/node_modules/@iron_adamant/package" "$work/node_modules/@iron_adamant/vigil"
tar -xzf "$plat_tgz" -C "$work/node_modules/@iron_adamant"
mv "$work/node_modules/@iron_adamant/package" "$work/node_modules/@iron_adamant/$pkg"

launcher="$work/node_modules/@iron_adamant/vigil/bin/vigil.js"
mcp_launcher="$work/node_modules/@iron_adamant/vigil/bin/vigil-mcp.js"
version_out="$(node "$launcher" --version)"
[[ "$version_out" == "vigil ${ver}" ]]

# A state folder of its own, so the check never touches the user's state.
export VIGIL_STATE_DIR="$work/state"
req='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"ci","version":"0"}}}'
want='"serverInfo":{"name":"vigil","version":"'"${ver}"'"}'
resp="$(printf '%s\n' "$req" | node "$launcher" mcp)"
[[ "$resp" == *"$want"* ]]
resp="$(printf '%s\n' "$req" | node "$mcp_launcher")"
[[ "$resp" == *"$want"* ]]

echo "npm pack ok ($pkg)"
