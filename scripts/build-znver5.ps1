<#
.SYNOPSIS
Optionally builds the AMD Zen 5 variant (vodka-znver5.exe) next to the main
x86-64-v3 vodka.exe. The launcher/selection keeps the x86-64-v3 binary as a
safe fallback whenever Zen 5 CPUID features or the second binary are absent.
#>
[CmdletBinding()]
param(
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [string]$TargetTriple = 'x86_64-pc-windows-msvc',
    [string]$Profile = 'release',
    [switch]$Pgo,
    [string]$ProfData,
    [switch]$Help
)

$ErrorActionPreference = 'Stop'
if ($Help) {
    Get-Help $PSCommandPath -Detailed
    return
}

$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
if (-not $TargetDir) { $TargetDir = Join-Path $repo 'target' }
$TargetDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($TargetDir)

$flags = '-C target-cpu=znver5'
if ($Pgo -or $ProfData) {
    if (-not $ProfData) { $ProfData = Join-Path $TargetDir 'pgo\vodka.profdata' }
    if (-not (Test-Path -LiteralPath $ProfData -PathType Leaf)) {
        throw "PGO profile not found at '$ProfData'. Run scripts/build-pgo.ps1 first or omit -Pgo."
    }
    $flags += " -Cprofile-use=$ProfData -Cllvm-args=-pgo-warn-missing-function"
}

$previous = @{
    RUSTFLAGS = $env:RUSTFLAGS
    CARGO_ENCODED_RUSTFLAGS = $env:CARGO_ENCODED_RUSTFLAGS
    CARGO_TARGET_DIR = $env:CARGO_TARGET_DIR
}
try {
    [Environment]::SetEnvironmentVariable('RUSTFLAGS', $flags, 'Process')
    [Environment]::SetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS', $null, 'Process')
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $TargetDir, 'Process')
    $ErrorActionPreference = 'Continue'
    if ($Profile -eq 'release') {
        & cargo build --release --locked -p larp --target $TargetTriple
    } else {
        & cargo build --profile $Profile --locked -p larp --target $TargetTriple
    }
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE." }
} finally {
    $ErrorActionPreference = 'Stop'
    foreach ($key in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($key, $previous[$key], 'Process')
    }
}

$dir = Join-Path $TargetDir "$TargetTriple\$Profile"
$exe = Join-Path $dir 'vodka.exe'
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "Built binary missing at '$exe'." }
$variant = Join-Path $dir 'vodka-znver5.exe'
Copy-Item -LiteralPath $exe -Destination $variant -Force
Write-Host "Wrote $variant (RUSTFLAGS=$flags). vodka.exe remains the x86-64-v3 fallback."
