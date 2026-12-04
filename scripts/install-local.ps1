# Build and install locally compiled Anix binaries and Layer 2 hooks on Windows.
# Usage:
#   .\scripts\install-local.ps1           # debug build
#   .\scripts\install-local.ps1 -Release  # release build
param(
    [switch]$Release,
    [string]$Prefix = ""
)

$ErrorActionPreference = "Stop"

$RootDir = Split-Path -Parent $PSScriptRoot
$HomeDir = if ($env:USERPROFILE) { $env:USERPROFILE } elseif ($env:HOME) { $env:HOME } else { $HOME }
if (-not $Prefix) {
    $Prefix = if ($env:ANIX_PREFIX) { $env:ANIX_PREFIX } else { Join-Path $HomeDir ".local" }
}
$ConfigRoot = if ($env:XDG_CONFIG_HOME) { $env:XDG_CONFIG_HOME } else { Join-Path $HomeDir ".config" }
$ConfigDir = Join-Path $ConfigRoot "anix"

Push-Location $RootDir
try {
    if ($Release) {
        cargo build --release --workspace
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }
        $BinSrc = Join-Path $RootDir "target\release"
    } else {
        cargo build --workspace
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        $BinSrc = Join-Path $RootDir "target\debug"
    }
} finally {
    Pop-Location
}

$BinDir = Join-Path $Prefix "bin"
$LibexecDir = Join-Path $Prefix "libexec\anix"
$ToolsDir = Join-Path $LibexecDir "tools"
$HooksDir = Join-Path $ConfigDir "hooks\pre-context.d"
New-Item -ItemType Directory -Force -Path $BinDir, $LibexecDir, $ToolsDir, $HooksDir | Out-Null

function Link-OrCopy([string]$Src, [string]$Dst) {
    Remove-Item -Force -ErrorAction SilentlyContinue $Dst
    try {
        New-Item -ItemType HardLink -Path $Dst -Target $Src | Out-Null
    } catch {
        Copy-Item -Path $Src -Destination $Dst -Force
    }
}

Copy-Item (Join-Path $BinSrc "anix.exe") (Join-Path $BinDir "anix.exe") -Force
foreach ($b in @("msh.exe", "anix-approve.exe", "anix-hook.exe", "anix-provider.exe")) {
    Copy-Item (Join-Path $BinSrc $b) (Join-Path $LibexecDir $b) -Force
}
$provExe = Join-Path $LibexecDir "anix-provider.exe"
foreach ($alias in @("anix-provider-openai-responses.exe", "anix-provider-openai-compat.exe", "anix-provider-anthropic.exe")) {
    Link-OrCopy $provExe (Join-Path $LibexecDir $alias)
}
foreach ($tool in @("aview.exe", "aclr.exe", "aplan.exe", "asub.exe", "aedit.exe")) {
    Copy-Item (Join-Path $BinSrc $tool) (Join-Path $ToolsDir $tool) -Force
}

$hookExe = Join-Path $LibexecDir "anix-hook.exe"
foreach ($hookName in @("10-agents-md.exe", "15-memory.exe", "20-skills.exe", "30-tips.exe")) {
    $dst = Join-Path $HooksDir $hookName
    if (-not (Test-Path $dst)) { Link-OrCopy $hookExe $dst }
}

Write-Host "Installed Anix binaries into $Prefix"
& (Join-Path $BinDir "anix.exe") --version
