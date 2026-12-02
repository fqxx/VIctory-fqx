# Builds the opt-in Lua sidecar (addons/victory-lua) and puts victory_lua.dll
# beside victory.exe: $env:CARGO_TARGET_DIR\release when that is set, else
# target\release. The sidecar has its own Cargo.lock and its own target folder,
# so the workspace lock (part of the shader cache key) is untouched.
$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$addon = Join-Path $root 'addons\victory-lua'
cargo build --release --locked --manifest-path (Join-Path $addon 'Cargo.toml') --target-dir (Join-Path $addon 'target')
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$dll = Join-Path $addon 'target\release\victory_lua.dll'
$targets = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
$dest = Join-Path $targets 'release'
New-Item -ItemType Directory -Force $dest | Out-Null
Copy-Item $dll $dest -Force
Write-Host "victory_lua.dll -> $dest"
