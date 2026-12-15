$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath $PSScriptRoot
try {
    cargo build --locked --release --bin syncclip
    if ($LASTEXITCODE -ne 0) { throw 'Cargo release build failed' }
    $destination = Join-Path $PSScriptRoot 'dist'
    New-Item -ItemType Directory -Path $destination -Force | Out-Null
    $archive = Join-Path $destination 'SyncClip-Windows-x64.zip'
    $assets = @(
        (Join-Path $PSScriptRoot 'target\release\syncclip.exe')
        (Join-Path $PSScriptRoot '使用说明.txt')
    )
    Compress-Archive -LiteralPath $assets -DestinationPath $archive -Force
    Get-FileHash -LiteralPath $archive -Algorithm SHA256
} finally {
    Pop-Location
}
