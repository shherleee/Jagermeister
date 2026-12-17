<#
.SYNOPSIS
Records a fresh PGO profile for VODKA and builds a profile-guided x86-64-v3 binary
(optionally also building the AMD Zen 5 variant).

.DESCRIPTION
Own profile pipeline (never copies a foreign profdata file):
  1. cargo build --release with -C target-cpu=x86-64-v3 -Cprofile-generate=<raw>
  2. run the instrumented vodka.exe with your training arguments (the title writes
     its profile on clean exit or when LARP_PGO_STOP_FILE appears)
  3. llvm-profdata merge over the collected .profraw files
  4. cargo build --release with -C target-cpu=x86-64-v3 -Cprofile-use=<profdata>
     -Cllvm-args=-pgo-warn-missing-function

The final x86-64-v3 binary is copied to <PgoDir>\vodka-pgo.exe. With -Znver5 a
second binary is also built with RUSTFLAGS="-C target-cpu=znver5" and the same
profile, copied to <PgoDir>\vodka-znver5.exe.

.PARAMETER TrainingArgs
Arguments for the instrumented vodka.exe, e.g. @('run', 'D:\game\game_scarlett_master.exe', '--execute').
.PARAMETER TrainingSeconds
Optional time limit (seconds) for the training run. When it expires the script
creates LARP_PGO_STOP_FILE so the title exits cleanly and flushes its profile.
Without it the instrumented process is waited for until it exits on its own.

.EXAMPLE
.\scripts\build-pgo.ps1 -TrainingArgs @('run', 'D:\game\game_scarlett_master.exe', '--execute') -TrainingSeconds 120
#>
[CmdletBinding()]
param(
    [string]$PgoDir,
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [string]$TargetTriple = 'x86_64-pc-windows-msvc',
    [string[]]$TrainingArgs = @(),
    [int]$TrainingSeconds = 0,
    [string[]]$TrainingEnv = @(),
    [switch]$Znver5,
    [switch]$Help
)

$ErrorActionPreference = 'Stop'
if ($Help) {
    Get-Help $PSCommandPath -Detailed
    return
}

function Set-ProcessEnv([string]$Name, $Value) {
    if ($null -eq $Value) {
        Remove-Item -LiteralPath "Env:$Name" -ErrorAction SilentlyContinue
    } else {
        [Environment]::SetEnvironmentVariable($Name, [string]$Value, 'Process')
    }
}

function Find-LlvmProfdata {
    if ($env:LLVM_PROFDATA -and (Test-Path -LiteralPath $env:LLVM_PROFDATA -PathType Leaf)) {
        return $env:LLVM_PROFDATA
    }
    $cmd = Get-Command llvm-profdata -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($cmd) { return $cmd.Source }
    $sysroot = (& rustc --print sysroot).Trim()
    $candidates = @(
        (Join-Path $sysroot "lib\rustlib\$TargetTriple\bin\llvm-profdata.exe"),
        (Join-Path $sysroot 'tools\llvm-tools-preview\bin\llvm-profdata.exe'),
        (Join-Path $sysroot 'lib\llvm-tools-preview\bin\llvm-profdata.exe')
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
    }
    throw "llvm-profdata was not found. Install it with 'rustup component add llvm-tools-preview' or set LLVM_PROFDATA."
}

function Invoke-CargoBuild([string]$Rustflags) {
    $previous = @{
        RUSTFLAGS = $env:RUSTFLAGS
        CARGO_ENCODED_RUSTFLAGS = $env:CARGO_ENCODED_RUSTFLAGS
        CARGO_TARGET_DIR = $env:CARGO_TARGET_DIR
    }
    try {
        Set-ProcessEnv 'RUSTFLAGS' $Rustflags
        Set-ProcessEnv 'CARGO_ENCODED_RUSTFLAGS' $null
        Set-ProcessEnv 'CARGO_TARGET_DIR' $TargetDir
        $ErrorActionPreference = 'Continue'
        & cargo build --release --locked -p larp --target $TargetTriple
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE (RUSTFLAGS=$Rustflags)" }
    } finally {
        $ErrorActionPreference = 'Stop'
        Set-ProcessEnv 'RUSTFLAGS' $previous.RUSTFLAGS
        Set-ProcessEnv 'CARGO_ENCODED_RUSTFLAGS' $previous.CARGO_ENCODED_RUSTFLAGS
        Set-ProcessEnv 'CARGO_TARGET_DIR' $previous.CARGO_TARGET_DIR
    }
}

function Quote-Arg([string]$Arg) {
    if ($Arg -match '[\s"]') {
        return '"' + ($Arg -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
    }
    return $Arg
}

$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
if (-not $TargetDir) { $TargetDir = Join-Path $repo 'target' }
$TargetDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($TargetDir)
if (-not $PgoDir) { $PgoDir = Join-Path $TargetDir 'pgo' }
$PgoDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($PgoDir)
if ($TargetDir -match '\s' -or $PgoDir -match '\s') {
    throw 'PGO paths must not contain whitespace (Cargo splits RUSTFLAGS on spaces).'
}
if ($TrainingArgs.Count -eq 0) {
    throw 'Pass -TrainingArgs, e.g. -TrainingArgs @("run", "D:\game\game_scarlett_master.exe", "--execute").'
}

$profdataTool = Find-LlvmProfdata
$rawDir = Join-Path $PgoDir 'raw'
$profData = Join-Path $PgoDir 'vodka.profdata'
$stopFile = Join-Path $PgoDir 'pgo.stop'
if (Test-Path -LiteralPath $PgoDir) {
    if (Test-Path -LiteralPath $rawDir) { Remove-Item -LiteralPath $rawDir -Recurse -Force }
    if (Test-Path -LiteralPath $stopFile) { Remove-Item -LiteralPath $stopFile -Force }
} else {
    New-Item -ItemType Directory -Path $PgoDir -Force | Out-Null
}
New-Item -ItemType Directory -Path $rawDir -Force | Out-Null

$baseFlags = '-C target-cpu=x86-64-v3'

Write-Host '[1/4] Building instrumented binary (-Cprofile-generate)...'
Invoke-CargoBuild "$baseFlags -Cprofile-generate=$rawDir"
$exe = Join-Path $TargetDir "$TargetTriple\release\vodka.exe"
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "Instrumented binary missing at '$exe'." }

Write-Host '[2/4] Running instrumented binary for training...'
$savedEnv = @{}
$trainEnv = @{
    LLVM_PROFILE_FILE = (Join-Path $rawDir 'vodka-%p.profraw')
    LARP_PGO_STOP_FILE = $stopFile
}
foreach ($item in $TrainingEnv) {
    $parts = $item -split '=', 2
    if ($parts.Count -ne 2) { throw "TrainingEnv entries must be NAME=VALUE: '$item'." }
    $trainEnv[$parts[0]] = $parts[1]
}
foreach ($key in $trainEnv.Keys) {
    $savedEnv[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
    Set-ProcessEnv $key $trainEnv[$key]
}
try {
    pushd $repo
    try {
        if ($TrainingSeconds -gt 0) {
            $argLine = ($TrainingArgs | ForEach-Object { Quote-Arg $_ }) -join ' '
            $proc = Start-Process -FilePath $exe -ArgumentList $argLine -PassThru
            $deadline = (Get-Date).AddSeconds($TrainingSeconds)
            while (-not $proc.HasExited -and (Get-Date) -lt $deadline) {
                Start-Sleep -Milliseconds 250
            }
            if (-not $proc.HasExited) {
                Set-Content -LiteralPath $stopFile -Value 'stop' -Encoding ascii
                $grace = (Get-Date).AddSeconds(30)
                while (-not $proc.HasExited -and (Get-Date) -lt $grace) {
                    Start-Sleep -Milliseconds 250
                }
                if (-not $proc.HasExited) { $proc.Kill() }
            }
        } else {
            $ErrorActionPreference = 'Continue'
            & $exe @TrainingArgs
            if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {
                Write-Warning "Training run exited with code $LASTEXITCODE; continuing if profile data was written."
            }
        }
    } finally {
        popd
    }
} finally {
    foreach ($key in $savedEnv.Keys) { Set-ProcessEnv $key $savedEnv[$key] }
}

$rawFiles = @(Get-ChildItem -LiteralPath $rawDir -Filter '*.profraw' -File -ErrorAction SilentlyContinue)
if ($rawFiles.Count -eq 0) { throw "No .profraw files were written under '$rawDir'." }

Write-Host "[3/4] Merging $($rawFiles.Count) .profraw file(s) with llvm-profdata merge..."
$mergeArgs = @('merge', '-o', $profData) + @($rawFiles | ForEach-Object { $_.FullName })
$ErrorActionPreference = 'Continue'
& $profdataTool @mergeArgs
if ($LASTEXITCODE -ne 0) { throw "llvm-profdata merge failed with exit code $LASTEXITCODE." }
$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $profData -PathType Leaf)) { throw "Profile data missing at '$profData'." }

Write-Host '[4/4] Building PGO binary (-Cprofile-use, x86-64-v3)...'
$pgoFlags = "$baseFlags -Cprofile-use=$profData -Cllvm-args=-pgo-warn-missing-function"
Invoke-CargoBuild $pgoFlags
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "PGO binary missing at '$exe'." }
$pgoOut = Join-Path $PgoDir 'vodka-pgo.exe'
Copy-Item -LiteralPath $exe -Destination $pgoOut -Force
Write-Host "Wrote $pgoOut (x86-64-v3, profile $profData)."

if ($Znver5) {
    Write-Host 'Building optional AMD Zen 5 binary (-C target-cpu=znver5)...'
    $znFlags = "-C target-cpu=znver5 -Cprofile-use=$profData -Cllvm-args=-pgo-warn-missing-function"
    Invoke-CargoBuild $znFlags
    $znOut = Join-Path $PgoDir 'vodka-znver5.exe'
    Copy-Item -LiteralPath $exe -Destination $znOut -Force
    Write-Host "Wrote $znOut (znver5). Keep vodka.exe (x86-64-v3) as the fallback."
}
