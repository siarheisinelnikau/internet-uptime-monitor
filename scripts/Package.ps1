param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
$repository = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
Push-Location -LiteralPath $repository
try {
    if (-not $SkipBuild) {
        cargo build --offline --locked --release --jobs 2 --target-dir target
        if ($LASTEXITCODE -ne 0) { throw 'Release build failed.' }
    }
    $manifest = Get-Content -LiteralPath (Join-Path $repository 'Cargo.toml') -Raw
    $match = [regex]::Match($manifest, '(?m)^version = "([0-9]+\.[0-9]+\.[0-9]+)"')
    if (-not $match.Success) { throw 'Missing stable package version.' }
    $version = $match.Groups[1].Value
    $source = Join-Path $repository 'target/release/internet-uptime-monitor.exe'
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw 'Release executable is missing.' }
    $metadata = [Diagnostics.FileVersionInfo]::GetVersionInfo($source)
    $parts = $version.Split('.')
    if ($metadata.ProductName -ne 'Internet Uptime Monitor' -or
        $metadata.FileMajorPart -ne [int]$parts[0] -or
        $metadata.FileMinorPart -ne [int]$parts[1] -or
        $metadata.FileBuildPart -ne [int]$parts[2]) { throw 'Executable version/identity does not match the package manifest. Build first.' }
    $dist = Join-Path $repository 'dist'
    New-Item -ItemType Directory -Path $dist -Force | Out-Null
    $name = "InternetUptimeMonitor-v$version.exe"
    $destination = Join-Path $dist $name
    Copy-Item -LiteralPath $source -Destination $destination
    $hash = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $dist 'SHA256SUMS.txt'), "$hash  $name`n", [Text.UTF8Encoding]::new($false))
    Write-Output $destination
    Write-Output "SHA256 $hash"
} finally { Pop-Location }
