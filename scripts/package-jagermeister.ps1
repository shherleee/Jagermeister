<#
.SYNOPSIS
Builds and packages the portable Windows x64 release of jagermeister by sher1y.

.DESCRIPTION
Builds vodka.exe and vodka-launcher.exe (unless -SkipBuild is given), stages the
portable distribution layout and writes dist/jagermeister-by-sher1y.zip.

.PARAMETER SkipBuild
Use existing release binaries instead of running cargo/pnpm builds.

.PARAMETER OutputDir
Directory for the final ZIP. Defaults to <repo>/dist.
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [string]$OutputDir
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
if (-not $OutputDir) { $OutputDir = Join-Path $repo 'dist' }
$OutputDir = [IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDir))
$zipName = 'jagermeister-by-sher1y.zip'
$zipPath = Join-Path $OutputDir $zipName
$stage = Join-Path $OutputDir ('.stage-jagermeister-' + [Guid]::NewGuid().ToString('N'))

function Fail([string]$Message) {
    throw $Message
}

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$File,
        [string[]]$Arguments = @(),
        [string]$WorkingDirectory = $repo,
        [hashtable]$Environment = @{}
    )
    $saved = @{}
    foreach ($key in $Environment.Keys) {
        $saved[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        [Environment]::SetEnvironmentVariable($key, [string]$Environment[$key], 'Process')
    }
    $previous = Get-Location
    try {
        Push-Location -LiteralPath $WorkingDirectory
        & $File @Arguments
        if ($LASTEXITCODE -ne 0) {
            Fail "Command failed with exit code ${LASTEXITCODE}: $File $($Arguments -join ' ')"
        }
    } finally {
        Pop-Location
        foreach ($key in $saved.Keys) {
            [Environment]::SetEnvironmentVariable($key, $saved[$key], 'Process')
        }
    }
}

function Find-Executable([string]$Name) {
    $command = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($command) { return $command.Source }
    return $null
}

function Find-Dxc {
    if ($env:DXC -and (Test-Path -LiteralPath $env:DXC -PathType Leaf)) { return $env:DXC }
    $roots = @()
    if ($env:WindowsSdkDir) { $roots += (Join-Path $env:WindowsSdkDir 'bin') }
    if (${env:ProgramFiles(x86)}) { $roots += (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin') }
    if ($env:ProgramFiles) { $roots += (Join-Path $env:ProgramFiles 'Windows Kits\10\bin') }
    $found = @()
    foreach ($root in $roots) {
        if (-not $root -or -not (Test-Path -LiteralPath $root)) { continue }
        $found += Get-ChildItem -LiteralPath $root -Filter dxc.exe -File -Recurse -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match '\\x64\\dxc\.exe$' }
    }
    if ($found.Count -gt 0) {
        return ($found | Sort-Object LastWriteTime -Descending | Select-Object -First 1).FullName
    }
    return (Find-Executable 'dxc')
}

function Resolve-ReleaseFile([string]$Label, [string[]]$Candidates) {
    foreach ($candidate in $Candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            $item = Get-Item -LiteralPath $candidate -Force
            if ($item.Length -le 0) { Fail "$Label at '$candidate' is empty." }
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                Fail "$Label at '$candidate' must not be a reparse point."
            }
            return $item.FullName
        }
    }
    Fail ("{0} not found. Checked:`n  {1}`nRun without -SkipBuild to build it first." -f $Label, ($Candidates -join "`n  "))
}

function Get-BuildId([string]$Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    $text = [Text.Encoding]::ASCII.GetString($bytes)
    $match = [regex]::Match($text, 'VODKA-BUILD-ID:([^;\x00]+);')
    if ($match.Success) { return $match.Groups[1].Value }
    return $null
}

function Get-ShaderPackId([string]$Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    $text = [Text.Encoding]::ASCII.GetString($bytes)
    $match = [regex]::Match($text, 'VODKA-SHADER-PACK:([0-9a-f]{64});')
    if ($match.Success) { return $match.Groups[1].Value }
    return $null
}

function Get-ShaderManifestSha256([string]$Directory, [string[]]$Names) {
    $packSha = [Security.Cryptography.SHA256]::Create()
    $fileSha = [Security.Cryptography.SHA256]::Create()
    $ms = New-Object IO.MemoryStream
    try {
        foreach ($name in ($Names | Sort-Object -Unique)) {
            $path = Join-Path $Directory ($name -replace '/', '\')
            if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
                Fail "Shader manifest entry missing at '$path'."
            }
            $bytes = [IO.File]::ReadAllBytes($path)
            if ($bytes.Length -lt 1 -or $bytes.Length -gt (16 * 1024 * 1024)) {
                Fail "Invalid shader file size for '$path': $($bytes.Length)."
            }
            $digest = $fileSha.ComputeHash($bytes)
            $nameBytes = [Text.Encoding]::UTF8.GetBytes($name)
            $ms.Write($nameBytes, 0, $nameBytes.Length)
            $ms.WriteByte(0)
            $ms.Write($digest, 0, $digest.Length)
        }
        $hashBytes = $packSha.ComputeHash($ms.ToArray())
        return (($hashBytes | ForEach-Object { $_.ToString('x2') }) -join '')
    } finally {
        $ms.Dispose()
        $fileSha.Dispose()
        $packSha.Dispose()
    }
}

function Copy-TreeFiltered {
    param(
        [string]$Source,
        [string]$Destination,
        [scriptblock]$Include
    )
    if (-not (Test-Path -LiteralPath $Source -PathType Container)) {
        Fail "Required directory '$Source' is missing."
    }
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    $root = (Get-Item -LiteralPath $Source).FullName.TrimEnd('\', '/')
    foreach ($file in Get-ChildItem -LiteralPath $root -Recurse -File -Force) {
        if ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            Fail "Reparse point inside '$root': '$($file.FullName)'."
        }
        $relative = $file.FullName.Substring($root.Length).TrimStart('\', '/')
        $normalized = $relative -replace '\\', '/'
        if ($Include -and -not (& $Include $normalized $file)) { continue }
        $target = Join-Path $Destination ($relative -replace '/', '\')
        $parent = Split-Path -Parent $target
        if (-not (Test-Path -LiteralPath $parent)) { New-Item -ItemType Directory -Path $parent -Force | Out-Null }
        Copy-Item -LiteralPath $file.FullName -Destination $target -Force
    }
}

$cargo = Find-Executable 'cargo'
$launcherDir = Join-Path $repo 'launcher'
$launcherCrateDir = Join-Path $launcherDir 'src-tauri'

if (-not $SkipBuild) {
    if (-not $cargo) { Fail 'cargo was not found on PATH.' }
    $dxc = Find-Dxc
    if (-not $dxc) { Fail 'dxc was not found. Install the Windows SDK or set DXC to dxc.exe.' }

    $pmExe = $null
    $pmPrefix = @()
    $pmKind = $null
    if (Get-Command pnpm -CommandType Application -ErrorAction SilentlyContinue) {
        $pmExe = Find-Executable 'pnpm'
        $pmKind = 'pnpm'
    } elseif (Get-Command corepack -CommandType Application -ErrorAction SilentlyContinue) {
        $corepackExe = Find-Executable 'corepack'
        if ($corepackExe) {
            $prevPref = $ErrorActionPreference
            $ErrorActionPreference = 'Continue'
            try {
                & $corepackExe pnpm --version *> $null
                $corepackOk = ($LASTEXITCODE -eq 0)
            } finally {
                $ErrorActionPreference = $prevPref
            }
            if ($corepackOk) {
                $pmExe = $corepackExe
                $pmPrefix = @('pnpm')
                $pmKind = 'pnpm'
            }
        }
    }
    if (-not $pmKind) {
        $npmExe = Find-Executable 'npm'
        if ($npmExe) {
            $pmExe = $npmExe
            $pmKind = 'npm'
        } else {
            Fail 'Neither pnpm, working corepack, nor npm was found on PATH.'
        }
    }

    Write-Host "[1/4] Building launcher web UI ($pmKind)..."
    if ($pmKind -eq 'pnpm') {
        Invoke-Native -File $pmExe -Arguments ($pmPrefix + @('install', '--frozen-lockfile')) -WorkingDirectory $launcherDir -Environment @{ COREPACK_ENABLE_AUTO_PIN = '0' }
        Invoke-Native -File $pmExe -Arguments ($pmPrefix + @('run', 'build')) -WorkingDirectory $launcherDir -Environment @{ COREPACK_ENABLE_AUTO_PIN = '0' }
    } else {
        if (-not (Test-Path -LiteralPath (Join-Path $launcherDir 'node_modules') -PathType Container)) {
            if (Test-Path -LiteralPath (Join-Path $launcherDir 'package-lock.json') -PathType Leaf) {
                Invoke-Native -File $pmExe -Arguments @('ci') -WorkingDirectory $launcherDir -Environment @{}
            } else {
                Invoke-Native -File $pmExe -Arguments @('install') -WorkingDirectory $launcherDir -Environment @{}
            }
        }
        Invoke-Native -File $pmExe -Arguments @('run', 'build') -WorkingDirectory $launcherDir -Environment @{}
    }

    Write-Host '[2/4] Building vodka.exe (release)...'
    $coreEnv = @{
        DXC = $dxc
        RUSTFLAGS = '-C target-cpu=x86-64-v3'
        CARGO_PROFILE_RELEASE_LTO = 'fat'
        CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '1'
    }
    Invoke-Native -File $cargo -Arguments @('build', '--release', '--locked', '-p', 'larp') -WorkingDirectory $repo -Environment $coreEnv

    Write-Host '[3/4] Building launcher (release)...'
    Invoke-Native -File $cargo -Arguments @('build', '--release', '--locked') -WorkingDirectory $launcherCrateDir -Environment @{}
} else {
    Write-Host '[1/3] Skipping builds (-SkipBuild).'
}

Write-Host '[Packaging] Resolving release binaries...'
$coreExe = Resolve-ReleaseFile 'vodka.exe' @(
    (Join-Path $repo 'target\release\vodka.exe'),
    (Join-Path $repo 'target\x86_64-pc-windows-msvc\release\vodka.exe')
)
$launcherExe = Resolve-ReleaseFile 'vodka-launcher.exe' @(
    (Join-Path $repo 'launcher\src-tauri\target\release\larp-launcher.exe'),
    (Join-Path $repo 'target\launcher\release\larp-launcher.exe'),
    (Join-Path $repo 'target\release\vodka-launcher.exe')
)

$coreId = Get-BuildId $coreExe
$launcherId = Get-BuildId $launcherExe
if (-not $coreId) { Write-Warning 'vodka.exe has no embedded VODKA-BUILD-ID.' }
if (-not $launcherId) { Write-Warning 'vodka-launcher.exe has no embedded VODKA-BUILD-ID.' }
if ($coreId -and $launcherId -and ($coreId -cne $launcherId)) {
    Write-Warning "Build IDs differ: vodka.exe='$coreId', launcher='$launcherId'."
} elseif ($coreId) {
    Write-Host "Build ID: $coreId"
}

if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
New-Item -ItemType Directory -Path $stage -Force | Out-Null

try {
    Write-Host '[Packaging] Staging distribution files...'
    Copy-Item -LiteralPath $coreExe -Destination (Join-Path $stage 'vodka.exe') -Force
    Copy-Item -LiteralPath $launcherExe -Destination (Join-Path $stage 'vodka-launcher.exe') -Force

    foreach ($name in @('README.md', 'CHANGELOG.md', 'LICENSE')) {
        $source = Join-Path $repo $name
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { Fail "Required root file '$name' is missing." }
        Copy-Item -LiteralPath $source -Destination (Join-Path $stage $name) -Force
    }

    $retiredPath = Join-Path $repo 'crates\larp-gpu\src\retired_shaders.rs'
    if (-not (Test-Path -LiteralPath $retiredPath -PathType Leaf)) {
        Fail "Required file '$retiredPath' is missing."
    }
    $retiredRaw = Get-Content -LiteralPath $retiredPath -Raw
    $retiredBlocks = [regex]::Matches(($retiredRaw -replace '(?m)//.*$', ''), '(?ms)^[ \t]*const RETIRED:\s*&\[&str\]\s*=\s*&\[(.*?)\];')
    if ($retiredBlocks.Count -ne 1) {
        Fail "Expected one RETIRED shader list in '$retiredPath'."
    }
    $retired = New-Object 'System.Collections.Generic.HashSet[string]'
    $retiredBlock = $retiredBlocks[0].Groups[1].Value.Trim() -replace ',$', ''
    if ($retiredBlock) {
        foreach ($entry in $retiredBlock.Split(',')) {
            $trimmed = $entry.Trim()
            if ($trimmed -cnotmatch '^"([0-9a-f]{16}\.(?:compute|pixel|vertex|mesh))"$') {
                Fail "Invalid RETIRED shader entry in '$retiredPath': '$entry'."
            }
            [void]$retired.Add($Matches[1])
        }
    }

    $shaderSourcesDir = Join-Path $repo 'shaders\replace'
    if (-not (Test-Path -LiteralPath $shaderSourcesDir -PathType Container)) {
        Fail "Shader sources directory '$shaderSourcesDir' is missing."
    }
    $shaderOutput = Join-Path $repo 'target\shader-replace'
    if (-not (Test-Path -LiteralPath $shaderOutput -PathType Container)) {
        Fail "Shader output '$shaderOutput' is missing. Run the build once (without -SkipBuild) or build vodka.exe first."
    }

    $latestInclude = Get-ChildItem -LiteralPath (Join-Path $repo 'shaders') -File -Recurse |
        Where-Object { $_.Extension -in '.hlsli', '.h' } |
        Sort-Object LastWriteTimeUtc -Descending |
        Select-Object -First 1

    $sources = @(Get-ChildItem -LiteralPath $shaderSourcesDir -File |
        Where-Object { $_.Extension -in '.hlsl', '.views', '.interface', '.cbvs', '.srvs', '.tsrvs', '.tuavs' } |
        Where-Object {
            $stem = [IO.Path]::GetFileNameWithoutExtension($_.Name).ToLowerInvariant()
            -not $retired.Contains($stem)
        })
    if (-not ($sources | Where-Object { $_.Extension -eq '.hlsl' })) {
        Fail 'No replacement shader sources found.'
    }

    function Resolve-ShaderOutputFile([IO.FileInfo]$Source, [string]$RelName) {
        $path = Join-Path $shaderOutput ($RelName -replace '/', '\')
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            Fail "Missing shader output '$path'."
        }
        $output = Get-Item -LiteralPath $path -Force
        if ($output.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            Fail "Reparse point inside '$shaderOutput': '$($output.FullName)'."
        }
        if ($Source.Extension -eq '.hlsl') {
            if ($output.Length -lt 32 -or $output.LastWriteTimeUtc -lt $Source.LastWriteTimeUtc -or
                ($latestInclude -and $output.LastWriteTimeUtc -lt $latestInclude.LastWriteTimeUtc)) {
                Fail "Shader output '$path' is incomplete or stale. Rebuild vodka.exe before packaging."
            }
        } elseif ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath $Source.FullName -Algorithm SHA256).Hash) {
            Fail "Shader metadata '$path' differs from its source. Rebuild vodka.exe before packaging."
        }
        return $output
    }

    $shadowName = '191ecaed66eea3b1.compute.dxil'
    $shaderFiles = [ordered]@{}
    foreach ($source in $sources) {
        $name = if ($source.Extension -eq '.hlsl') {
            [IO.Path]::ChangeExtension($source.Name, '.dxil').ToLowerInvariant()
        } else {
            $source.Name.ToLowerInvariant()
        }
        $shaderFiles[$name] = Resolve-ShaderOutputFile $source $name
        if ($name -eq $shadowName) {
            $odName = "nvidia-od/$shadowName"
            $od = Resolve-ShaderOutputFile $source $odName
            if ((Get-FileHash -LiteralPath $od.FullName -Algorithm SHA256).Hash -eq (Get-FileHash -LiteralPath $shaderFiles[$name].FullName -Algorithm SHA256).Hash) {
                Fail "Blackwell shader '$odName' is identical to the optimized shader. Rebuild vodka.exe before packaging."
            }
            $shaderFiles[$odName] = $od
        }
    }

    $shaderDest = Join-Path $stage 'shader-replace'
    New-Item -ItemType Directory -Path $shaderDest -Force | Out-Null
    if ($shaderFiles.Contains("nvidia-od/$shadowName")) {
        New-Item -ItemType Directory -Path (Join-Path $shaderDest 'nvidia-od') -Force | Out-Null
    }
    foreach ($name in $shaderFiles.Keys) {
        $target = Join-Path $shaderDest ($name -replace '/', '\')
        Copy-Item -LiteralPath $shaderFiles[$name].FullName -Destination $target -Force
    }
    $shaderCount = $shaderFiles.Count
    if ($shaderCount -eq 0) { Fail 'No shader-replace files were staged.' }

    $stagedPackSha = Get-ShaderManifestSha256 $shaderDest @($shaderFiles.Keys)
    $expectedPackSha = Get-ShaderPackId $launcherExe
    if (-not $expectedPackSha) {
        Fail "vodka-launcher.exe has no embedded VODKA-SHADER-PACK digest. Rebuild vodka-launcher.exe first."
    }
    if ($stagedPackSha -cne $expectedPackSha) {
        Fail "Staged shader-replace manifest SHA-256 ($stagedPackSha) differs from vodka-launcher.exe ($expectedPackSha). Rebuild vodka-launcher.exe after compiling shaders."
    }
    Write-Host "Shader pack SHA-256 verified: $stagedPackSha"

    $scriptsSource = Join-Path $repo 'scripts'
    Copy-TreeFiltered -Source $scriptsSource -Destination (Join-Path $stage 'scripts') -Include {
        param($relative, $file)
        return ($relative -notmatch '^tests(?:/|$)') -and ($relative -notmatch '\.pyc$')
    }

    $linuxSource = Join-Path $repo 'linux'
    $linuxDest = Join-Path $stage 'linux'
    New-Item -ItemType Directory -Path $linuxDest -Force | Out-Null
    foreach ($name in @('run.sh', 'setup.sh', 'common.sh', 'README.md')) {
        $source = Join-Path $linuxSource $name
        if (Test-Path -LiteralPath $source -PathType Leaf) {
            Copy-Item -LiteralPath $source -Destination (Join-Path $linuxDest $name) -Force
        }
    }

    $licensesDest = Join-Path $stage 'licenses'
    New-Item -ItemType Directory -Path $licensesDest -Force | Out-Null
    $licenseCopies = [ordered]@{
        'D3D12MA-LICENSE.txt' = 'crates\larp-gpu\d3d12ma\LICENSE.txt'
        'D3D12MA-NOTICES.txt' = 'crates\larp-gpu\d3d12ma\NOTICES.txt'
        'VI-Ultrawide-CREDITS.txt' = 'crates\larp-ultrawide\CREDITS.txt'
    }
    foreach ($name in $licenseCopies.Keys) {
        $source = Join-Path $repo $licenseCopies[$name]
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { Fail "License file '$source' is missing." }
        Copy-Item -LiteralPath $source -Destination (Join-Path $licensesDest $name) -Force
    }

    Write-Host '[Packaging] Creating ZIP...'
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    [IO.Compression.ZipFile]::CreateFromDirectory($stage, $zipPath, [IO.Compression.CompressionLevel]::Optimal, $false)

    $archive = [IO.Compression.ZipFile]::OpenRead($zipPath)
    try {
        $entries = @($archive.Entries | ForEach-Object { $_.FullName -replace '\\', '/' })
        foreach ($required in @('vodka.exe', 'vodka-launcher.exe', 'README.md', 'CHANGELOG.md', 'LICENSE')) {
            if ($entries -notcontains $required) { Fail "ZIP is missing required entry '$required'." }
        }
        foreach ($prefix in @('shader-replace/', 'scripts/', 'linux/', 'licenses/')) {
            if (-not ($entries | Where-Object { $_.StartsWith($prefix) -and $_.Length -gt $prefix.Length })) {
                Fail "ZIP is missing files under '$prefix'."
            }
        }
        if ($entries -notcontains 'licenses/D3D12MA-LICENSE.txt' -or $entries -notcontains 'licenses/D3D12MA-NOTICES.txt') {
            Fail 'ZIP is missing D3D12MA license files.'
        }
        $entryCount = $archive.Entries.Count
    } finally {
        $archive.Dispose()
    }

    $hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $sizeMb = [Math]::Round((Get-Item -LiteralPath $zipPath).Length / 1MB, 2)
    Write-Host ("Wrote {0} ({1} MB, {2} entries, {3} shader files)." -f $zipPath, $sizeMb, $entryCount, $shaderCount)
    Write-Host "SHA-256: $hash"
} finally {
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue }
}
