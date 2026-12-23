# Builds Zolt and installs it to .zolt in your user folder, or to the folder
# given as the first argument. Needs Rust: https://rustup.rs
param([string]$Target = (Join-Path $HOME ".zolt"))
$ErrorActionPreference = "Stop"

Push-Location $PSScriptRoot
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) {
        throw "building failed"
    }
    $bin = Join-Path $Target "bin"
    New-Item -ItemType Directory -Force $bin | Out-Null
    Copy-Item "target\release\zolt.exe", "target\release\zolt_launcher.exe" $bin
}
finally {
    Pop-Location
}

Write-Output "installed to $Target"
if (($env:Path -split ";") -notcontains $bin) {
    Write-Output "add it to your PATH with:"
    Write-Output "  [Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path', 'User') + ';$bin', 'User')"
}
