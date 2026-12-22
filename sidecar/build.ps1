# Rebuilds the bundled built-in Tailscale helper that HomeTunes embeds in
# HomeTunes.exe. Run from any folder:
#
#   powershell -ExecutionPolicy Bypass -File sidecar\build.ps1
#
# Requires Go 1.27.5 (or a newer 1.27.x toolchain) on PATH. Set GOTOOLCHAIN=local
# if you do not want Go to download a different toolchain automatically. The
# resulting bin\hometunes-tailscale.exe is checked in so ordinary Rust builds
# never need Go.
param(
    [string]$Go = "go"
)

$ErrorActionPreference = "Stop"
Push-Location $PSScriptRoot
try {
    if (-not $env:GOTOOLCHAIN) { $env:GOTOOLCHAIN = "local" }
    & $Go version
    if ($LASTEXITCODE -ne 0) { throw "Go was not found. Install Go 1.27.5 or pass -Go <path-to-go.exe>." }

    & $Go vet ./...
    if ($LASTEXITCODE -ne 0) { throw "go vet failed" }

    New-Item -ItemType Directory -Force bin | Out-Null
    & $Go build -mod=readonly -trimpath -ldflags="-s -w" -o bin\hometunes-tailscale.exe .
    if ($LASTEXITCODE -ne 0) { throw "go build failed" }

    $exe = Get-Item bin\hometunes-tailscale.exe
    $hash = (Get-FileHash $exe.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Host ("Built {0} ({1:N0} bytes)" -f $exe.FullName, $exe.Length)
    Write-Host "SHA-256: $hash"
} finally {
    Pop-Location
}
