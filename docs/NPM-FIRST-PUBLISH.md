# First npm publish and trusted publishing

The release workflow (`.github/workflows/release.yml`, job `npm`) publishes
four packages after the GitHub Release on every `v*` tag. npm trusted
publishing (OIDC from GitHub Actions, no token) can only be set up on a
package that already exists, so the owner publishes each package once by
hand, as a `0.0.0` placeholder, and then names this repository's workflow as
its trusted publisher. After that, tags publish with no secret.

The four packages:

| Package | What it holds |
|---|---|
| `@iron_adamant/vigil` | The launcher: the `vigil` and `vigil-mcp` bins |
| `@iron_adamant/vigil-darwin-x64` | macOS Intel binaries |
| `@iron_adamant/vigil-darwin-arm64` | macOS Apple silicon binaries |
| `@iron_adamant/vigil-windows-x64` | Windows x86_64 binaries |

There is no Linux package: Vigil supports macOS and 64-bit Windows.

Do this once, on a Mac, signed in to npm as an owner of the `@iron_adamant`
scope (`npm whoami` prints the account). Do not run it from inside the
repository: the placeholders are built in a temporary folder.

## 1. Make the four placeholders

```sh
work="$(mktemp -d)"
cd "$work"
for p in vigil vigil-darwin-x64 vigil-darwin-arm64 vigil-windows-x64; do
  mkdir "$p"
  cat > "$p/package.json" <<JSON
{
  "name": "@iron_adamant/$p",
  "version": "0.0.0",
  "description": "Placeholder for trusted publishing setup. Use a later version.",
  "license": "MIT",
  "repository": {
    "type": "git",
    "url": "git+https://github.com/IronAdamant/Vigil.git"
  }
}
JSON
done
ls
```

The placeholders have no `bin` and no `optionalDependencies`, so installing
`0.0.0` by mistake does nothing.

## 2. Publish each placeholder

Still in `$work`. Each command opens the browser for npm's web sign-in (and
two-factor check); finish it there and the publish completes. `script` gives
npm the terminal it wants for that prompt; `< /dev/null` stops it waiting on
the keyboard. The `./` prefix keeps npm from reading the folder name as a
GitHub repository.

```sh
for p in vigil-darwin-x64 vigil-darwin-arm64 vigil-windows-x64 vigil; do
  script -q /dev/null npm publish --access public --auth-type=web "./$p" < /dev/null
done
```

Check all four exist:

```sh
for p in vigil vigil-darwin-x64 vigil-darwin-arm64 vigil-windows-x64; do
  npm view "@iron_adamant/$p" version
done
```

Each prints `0.0.0`.

## 3. Name the release workflow as each package's trusted publisher

```sh
for p in vigil vigil-darwin-x64 vigil-darwin-arm64 vigil-windows-x64; do
  npx -y npm@latest trust github "@iron_adamant/$p" --file release.yml \
    --repository IronAdamant/Vigil --allow-publish --yes
done
```

`--file` is the workflow file name only, not its path. The package page on
npmjs.com, under Settings, then shows the trusted publisher.

## 4. Release

- Leave the repository secret `NPM_TOKEN` unset (or delete it). When it is
  set the workflow publishes with it instead, and a stale token overrides
  OIDC and fails with E404.
- Push a `v*` tag. The workflow builds the three binaries at that tag,
  publishes the GitHub Release with `SHA256SUMS`, then publishes the three
  platform packages and the launcher (all `--provenance`).
- For a tag that already exists (such as `v0.1.0`, released before this
  workflow, with no archives), run the workflow by hand (Actions, Release,
  Run workflow) with the tag. It builds that tag, adds the archives and
  `SHA256SUMS` to the existing release (its notes are kept), and publishes
  to npm. A package version already on npm is skipped, so a re-run is safe.

Remove the temporary folder afterwards: `rm -rf "$work"`.
