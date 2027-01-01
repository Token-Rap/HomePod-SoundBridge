$ErrorActionPreference = 'Stop'
$targetTriple = 'x86_64-pc-windows-msvc'
Push-Location -LiteralPath $PSScriptRoot
try {
    cargo build --release --locked --target $targetTriple
    if ($LASTEXITCODE -ne 0) { throw 'Cargo release build failed.' }

    $cargoMetadata = cargo metadata --locked --format-version 1 --filter-platform $targetTriple
    if ($LASTEXITCODE -ne 0) { throw 'Cargo could not read dependency metadata.' }
    $metadata = $cargoMetadata | ConvertFrom-Json
    $destination = Join-Path $PSScriptRoot 'target/portable'
    New-Item -ItemType Directory -Path $destination -Force | Out-Null

    $notices = [System.Collections.Generic.List[string]]::new()
    $notices.Add('HomePod Cast Rust dependencies for x86_64-pc-windows-msvc')
    foreach ($package in ($metadata.packages | Where-Object source | Sort-Object name,version)) {
        $directory = Split-Path -Parent $package.manifest_path
        $licenses = @(Get-ChildItem -LiteralPath $directory -File | Where-Object {
            $_.Name -match '^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|UNLICENSE)([._-]|$)'
        } | Sort-Object Name)
        if ($package.license_file) {
            $file = Get-Item -LiteralPath (Join-Path $directory $package.license_file)
            if ($file.FullName -notin $licenses.FullName) { $licenses += $file }
        }
        if (-not $licenses) { throw ('Missing license text for ' + $package.name) }
        $notices.Add('')
        $notices.Add(('{0} {1}  {2}' -f $package.name, $package.version, $package.license))
        foreach ($license in $licenses) {
            $notices.Add('')
            $notices.Add($license.Name)
            $notices.Add([System.IO.File]::ReadAllText($license.FullName))
        }
    }
    $notices | Set-Content -LiteralPath (Join-Path $destination 'DEPENDENCY-LICENSES.txt') -Encoding UTF8
    Copy-Item -LiteralPath @('LICENSE', 'THIRD-PARTY-NOTICES.md', 'README.md', 'README.zh-CN.md') -Destination $destination
    Copy-Item -LiteralPath 'licenses' -Destination $destination -Recurse -Force
    Copy-Item -LiteralPath "target/$targetTriple/release/homepod-cast-rust.exe" -Destination $destination
    Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $destination 'homepod-cast-rust.exe')
} finally {
    Pop-Location
}
