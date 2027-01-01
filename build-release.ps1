[CmdletBinding()]
param(
    [string]$OutputDirectory = (Join-Path $PSScriptRoot 'target/homepod-soundbridge-dist'),
    [switch]$Verify,
    [switch]$Headless
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'
$target = 'x86_64-pc-windows-msvc'
$toolchain = '1.98.1'
$archiveName = 'HomePod-SoundBridge-windows-x64.zip'
$encoding = [Text.UTF8Encoding]::new($false)
$entries = @('HomePodSoundBridge.exe', 'README.md', 'README.zh-CN.md', 'LICENSE', 'THIRD-PARTY-NOTICES.md', 'DEPENDENCY-LICENSES.txt')

function Invoke-Cargo([string[]]$Arguments) {
    & cargo @Arguments
    if ($LASTEXITCODE -ne 0) { throw "Cargo failed with exit code $LASTEXITCODE." }
}

function Get-LicenseText($metadata) {
    $lines = [Collections.Generic.List[string]]::new()
    $lines.Add("HomePod SoundBridge dependency notices for $target")
    $packageById = @{}
    foreach ($package in $metadata.packages) { $packageById[$package.id] = $package }
    $reachable = [Collections.Generic.HashSet[string]]::new()
    $queue = [Collections.Generic.Queue[string]]::new()
    $nodes = @{}
    foreach ($node in $metadata.resolve.nodes) { $nodes[$node.id] = $node }
    $queue.Enqueue($metadata.resolve.root)
    while ($queue.Count) {
        $id = $queue.Dequeue()
        if (!$reachable.Add($id)) { continue }
        foreach ($dependency in $nodes[$id].deps) {
            if (@($dependency.dep_kinds | Where-Object { $_.kind -ne 'dev' }).Count) {
                $queue.Enqueue($dependency.pkg)
            }
        }
    }
    $ids = [string[]]@($reachable | Where-Object { $null -ne $packageById[$_].source })
    [Array]::Sort($ids, [StringComparer]::Ordinal)
    foreach ($id in $ids) {
        $package = $packageById[$id]
        $directory = Split-Path -Parent $package.manifest_path
        $licenses = [string[]]@(Get-ChildItem -LiteralPath $directory -File | Where-Object {
            $_.Name -match '^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|UNLICENSE)([._-]|$)'
        } | ForEach-Object FullName)
        if ($package.license_file) {
            $explicit = (Get-Item -LiteralPath (Join-Path $directory $package.license_file)).FullName
            if ($explicit -cnotin $licenses) { $licenses += $explicit }
        }
        if (!$licenses.Count) { throw "Missing license text for $($package.name) $($package.version)." }
        [Array]::Sort($licenses, [StringComparer]::Ordinal)
        $lines.Add("")
        $lines.Add(("{0} {1}  {2}" -f $package.name, $package.version, $package.license))
        foreach ($license in $licenses) {
            $lines.Add("")
            $lines.Add([IO.Path]::GetFileName($license))
            $lines.Add([IO.File]::ReadAllText($license).Replace("`r`n", "`n"))
        }
    }
    return ($lines -join "`n") + "`n"
}

function Assert-WindowsX64([string]$path) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($path))
    try {
        if ($reader.ReadUInt16() -ne 0x5A4D) { throw 'The release binary lacks a DOS header.' }
        $reader.BaseStream.Position = 0x3C
        $reader.BaseStream.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw 'The release binary is not a Windows x64 PE.'
        }
    } finally {
        $reader.Dispose()
    }
}

$destination = [IO.Path]::GetFullPath($OutputDirectory)
$staging = $null
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
Push-Location -LiteralPath $PSScriptRoot
try {
    $version = & rustc --version
    if ($LASTEXITCODE -ne 0 -or $version -notmatch "^rustc $([regex]::Escape($toolchain)) ") {
        throw "Use Rust $toolchain for the Windows release build."
    }
    if ($Verify) {
        Invoke-Cargo @('fmt', '--all', '--', '--check')
        Invoke-Cargo @('clippy', '--locked', '--target', $target, '--all-targets', '--', '-D', 'warnings')
        $testArgs = @('--test-threads=1')
        if ($Headless) {
            $testArgs += @(
                '--skip', 'native_window_and_tray_follow_mock_receiver_and_persist_buffer',
                '--skip', 'switching_stream_mode_while_connected_reconnects_immediately',
                '--skip', 'dropout_metrics_separate_capture_schedule_resends_and_disconnect'
            )
        }
        Invoke-Cargo (@('test', '--locked', '--target', $target, '--') + $testArgs)
    }

    # Retain the static CRT and avoid embedding checkout or Cargo cache paths in the EXE.
    $cargoRoot = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        '-C', 'target-feature=+crt-static',
        "--remap-path-prefix=$PSScriptRoot=/homepod-soundbridge",
        "--remap-path-prefix=$cargoRoot=/cargo"
    ) -join [char]0x1F
    $metadata = (Invoke-Cargo @('metadata', '--locked', '--format-version', '1', '--filter-platform', $target)) | ConvertFrom-Json
    Invoke-Cargo @('build', '--release', '--locked', '--target', $target)

    $exe = Join-Path $metadata.target_directory "$target/release/homepod-cast-rust.exe"
    Assert-WindowsX64 $exe
    New-Item -ItemType Directory -Path $destination -Force | Out-Null
    $staging = Join-Path $destination ('.stage-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $staging | Out-Null
    Copy-Item -LiteralPath $exe -Destination (Join-Path $staging 'HomePodSoundBridge.exe')
    foreach ($name in @('README.md', 'README.zh-CN.md', 'LICENSE', 'THIRD-PARTY-NOTICES.md')) {
        # Normalize line endings so checkout settings do not change the ZIP contents.
        $body = [IO.File]::ReadAllText((Join-Path $PSScriptRoot $name)).Replace("`r`n", "`n")
        [IO.File]::WriteAllText((Join-Path $staging $name), $body, $encoding)
    }
    [IO.File]::WriteAllText((Join-Path $staging 'DEPENDENCY-LICENSES.txt'), (Get-LicenseText $metadata), $encoding)

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    Add-Type -AssemblyName System.IO.Compression
    $zipPath = Join-Path $staging $archiveName
    $zip = [IO.Compression.ZipFile]::Open($zipPath, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($name in $entries) {
            $entry = $zip.CreateEntry($name, [IO.Compression.CompressionLevel]::Optimal)
            $entry.LastWriteTime = [DateTimeOffset]::new(1980, 1, 1, 0, 0, 0, [TimeSpan]::Zero)
            $source = [IO.File]::OpenRead((Join-Path $staging $name))
            try {
                $sink = $entry.Open()
                try { $source.CopyTo($sink) }
                finally { $sink.Dispose() }
            } finally {
                $source.Dispose()
            }
        }
    } finally {
        $zip.Dispose()
    }
    $zip = [IO.Compression.ZipFile]::OpenRead($zipPath)
    try {
        if (($zip.Entries.FullName -join '|') -cne ($entries -join '|')) { throw 'ZIP entries do not match the allowlist.' }
        foreach ($entry in $zip.Entries) {
            $stream = $entry.Open()
            try {
                $hash = (Get-FileHash -Algorithm SHA256 -InputStream $stream).Hash
                if ($hash -cne (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $staging $entry.Name)).Hash) {
                    throw "ZIP content verification failed for $($entry.Name)."
                }
            } finally {
                $stream.Dispose()
            }
        }
    } finally {
        $zip.Dispose()
    }
    $hashName = "$archiveName.sha256"
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $staging $hashName), "$hash  $archiveName`n", $encoding)
    Move-Item -LiteralPath $zipPath -Destination (Join-Path $destination $archiveName) -Force
    Move-Item -LiteralPath (Join-Path $staging $hashName) -Destination (Join-Path $destination $hashName) -Force
    Write-Output "$hash  $archiveName"
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    if ($staging -and (Test-Path -LiteralPath $staging)) {
        $resolved = (Resolve-Path -LiteralPath $staging).Path
        if ([IO.Path]::GetDirectoryName($resolved) -eq $destination -and
            [IO.Path]::GetFileName($resolved) -match '^\.stage-[0-9a-f]{32}$') {
            Remove-Item -LiteralPath $resolved -Recurse -Force
        }
    }
    Pop-Location
}
