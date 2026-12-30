# Installation

No GitHub Release has been published yet (the workspace version in [`Cargo.toml`](../Cargo.toml) is `0.2.0`, and no release tags or package manifests are published yet). Until the first release is published, build and install Laine from source with Cargo.

## Availability by Method

| Method | Platforms | Availability |
| --- | --- | --- |
| Cargo (`cargo install` / `cargo build`) | Linux, macOS, Windows | Available now (requires Rust `1.98.0+` and Git on `PATH`) |
| Scoop | Windows x64 | Available from the first published release |
| Homebrew | macOS ARM64, Linux x64 | Available from the first published release |
| Direct release archive download | Linux x64 (GNU libc), macOS ARM64, Windows x64 | Available from the first published release |

## Build from Source with Cargo (Available Now)

Requires Rust `1.98.0+` (`rust-version = "1.98.0"` in `Cargo.toml`) and Git available on `PATH`.

```bash
# Install directly from GitHub
cargo install --locked --git https://github.com/javierhr1/laine laine-cli

# Or install from a local checkout
cargo install --locked --path crates/laine-cli

# Or build a release binary without installing
cargo build --release --locked -p laine-cli --bin laine

# Or run directly inside the workspace
cargo run -p laine-cli -- --help
```

Verify the installed binary:

```bash
laine --version
```

## Prebuilt Binaries (From First Published Release)

The release workflow ([`.github/workflows/release.yml`](../.github/workflows/release.yml)) builds prebuilt archives for three targets:

- Linux x64 (GNU libc): `x86_64-unknown-linux-gnu` (`.tar.gz`)
- macOS ARM64 (Apple silicon): `aarch64-apple-darwin` (`.tar.gz`)
- Windows x64: `x86_64-pc-windows-msvc` (`.zip`)

It also publishes `bucket/laine.json` (Scoop) and `Formula/laine.rb` (Homebrew) after a release is published. None of the commands below will succeed until the first release is published.

### Scoop (Windows)

```powershell
scoop bucket add laine https://github.com/javierhr1/laine
scoop install laine/laine
```

### Homebrew (macOS ARM64, Linux x64)

```bash
brew tap javierhr1/laine https://github.com/javierhr1/laine
brew install javierhr1/laine/laine
```

### Direct Download and Checksum Verification

Each archive on the [releases page](https://github.com/javierhr1/laine/releases) ships with a matching `.sha256` file, and `SHA256SUMS.txt` lists all three archives. Replace `<TAG>` with a published release tag (for example `v0.3.0`) and verify the checksum before extracting.

#### Linux x64 and macOS ARM64

```bash
TAG="<TAG>"
TARGET="x86_64-unknown-linux-gnu" # macOS ARM64: aarch64-apple-darwin
ASSET="laine-${TAG}-${TARGET}.tar.gz"
BASE="https://github.com/javierhr1/laine/releases/download/${TAG}"
curl -fLO "${BASE}/${ASSET}"
curl -fLO "${BASE}/${ASSET}.sha256"
# macOS: use "shasum -a 256 -c" instead of "sha256sum -c"
sha256sum -c "${ASSET}.sha256" && tar -xzf "${ASSET}" laine
```

#### Windows x64 (PowerShell)

```powershell
$tag = "<TAG>"
$asset = "laine-$tag-x86_64-pc-windows-msvc.zip"
$base = "https://github.com/javierhr1/laine/releases/download/$tag"
Invoke-WebRequest "$base/$asset" -OutFile $asset
Invoke-WebRequest "$base/$asset.sha256" -OutFile "$asset.sha256"
$expected = (Get-Content "$asset.sha256").Split(" ")[0]
if ((Get-FileHash $asset -Algorithm SHA256).Hash -ne $expected) { throw "SHA-256 mismatch for $asset" }
Expand-Archive $asset -DestinationPath laine
```

Move the extracted `laine` (or `laine.exe`) binary to a directory on your `PATH`.

## Next Steps

- [Configuration Reference](./configuration.md) to set up `laine.toml` or named workspaces.
- [GitHub Action](./github-action.md) to run Laine in CI.
- [MCP Server](./mcp.md) to connect coding agents over stdio.
