# Builds release binaries and packages them as target\ClipDat-<version>.msi.
# Failures are detected through exit codes: cargo reports progress on stderr, which
# Windows PowerShell would otherwise treat as an error.
$root = Split-Path $PSScriptRoot
Push-Location $root
try {
    cargo build --release --workspace
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

    $version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
    dotnet tool restore | Out-Null
    $output = "target\ClipDat-$version.msi"
    dotnet tool run wix build installer\ClipDat.wxs -arch x64 -d "Version=$version" -d "BinDir=$root\target\release" -o $output
    if ($LASTEXITCODE -ne 0) { throw "wix build failed" }
    Write-Output "Built $output"
}
finally {
    Pop-Location
}
