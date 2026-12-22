$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
node test.mjs
if ($LASTEXITCODE) { exit 1 }
cargo test --release
if ($LASTEXITCODE) { exit 1 }
cargo build --release
if ($LASTEXITCODE) { exit 1 }
New-Item -ItemType Directory -Force plugin\bin | Out-Null
Copy-Item target\release\music-text.exe plugin\bin\
# Compress-Archive in PowerShell 5.1 writes backslash paths, tar does not.
& "$env:SystemRoot\System32\tar.exe" -a -cf music-text.zip -C plugin plugin.json index.js bin
if ($LASTEXITCODE) { exit 1 }
