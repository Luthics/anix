# One-line Windows installer for Anix (https://github.com/Luthics/anix)
# Requires Windows 10 (1809+) or Windows 11 (built-in tar.exe and curl.exe).
#
# Usage (PowerShell 5.1 / PowerShell 7):
#   irm https://raw.githubusercontent.com/Luthics/anix/main/install.ps1 | iex
#
# Environment overrides (for `irm ... | iex`):
#   $env:ANIX_VERSION = "v0.0.13"            # Pin a specific release tag (default: latest)
#   $env:ANIX_PREFIX  = "$HOME\.local"       # Install prefix (default: %USERPROFILE%\.local)
#   $env:ANIX_REPO    = "Luthics/anix"
#   $env:ANIX_NO_MODIFY_PATH = "1"           # Skip adding bin dir to User PATH
#   $env:GITHUB_TOKEN / $env:GH_TOKEN        # Optional token for private repos
param(
    [string]$Version = "",
    [string]$Prefix = "",
    [switch]$NoModifyPath
)

$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion.Major -lt 6) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
}

$Repo = if ($env:ANIX_REPO) { $env:ANIX_REPO } else { "Luthics/anix" }
$HomeDir = if ($env:USERPROFILE) { $env:USERPROFILE } elseif ($env:HOME) { $env:HOME } else { $HOME }
if (-not $Prefix) {
    $Prefix = if ($env:ANIX_PREFIX) { $env:ANIX_PREFIX } else { Join-Path $HomeDir ".local" }
}
if (-not $Version -and $env:ANIX_VERSION) { $Version = $env:ANIX_VERSION }
if (-not $NoModifyPath -and $env:ANIX_NO_MODIFY_PATH -eq "1") { $NoModifyPath = $true }
$ConfigRoot = if ($env:XDG_CONFIG_HOME) { $env:XDG_CONFIG_HOME } else { Join-Path $HomeDir ".config" }
$ConfigDir = Join-Path $ConfigRoot "anix"
$AgentsDir = Join-Path $ConfigDir "agents"
$Token = if ($env:GITHUB_TOKEN) { $env:GITHUB_TOKEN } elseif ($env:GH_TOKEN) { $env:GH_TOKEN } else { "" }

function Get-AnixTarget {
    $arch = $null
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $arch = $env:PROCESSOR_ARCHITECTURE
    }
    switch -Regex ($arch) {
        "^(X64|AMD64)$" { return "x86_64-pc-windows-msvc" }
        "^Arm64$"       { return "aarch64-pc-windows-msvc" }
        default         { throw "Unsupported Windows architecture: $arch" }
    }
}

function Resolve-LatestVersion {
    # 1. Public redirect (avoids GitHub API rate limit)
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        $eff = & curl.exe -fsSL -o NUL -w "%{url_effective}" "https://github.com/$Repo/releases/latest" 2>$null
        if ($LASTEXITCODE -eq 0 -and $eff) {
            $tag = ($eff.TrimEnd('/') -split '/')[-1]
            if ($tag -like "v*") { return $tag }
        }
    }
    # 2. GitHub API (with optional token)
    try {
        $headers = @{ Accept = "application/vnd.github+json"; "User-Agent" = "anix-installer" }
        if ($Token) { $headers["Authorization"] = "Bearer $Token" }
        $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
        if ($rel.tag_name -like "v*") { return $rel.tag_name }
    } catch {}
    # 3. Authenticated `gh` CLI fallback
    if (Get-Command gh -ErrorAction SilentlyContinue) {
        $tag = (& gh release view -R $Repo --json tagName -q .tagName 2>$null)
        if ($LASTEXITCODE -eq 0 -and $tag -and $tag.Trim() -like "v*") { return $tag.Trim() }
    }
    throw "Failed to resolve latest release tag for $Repo. Set `$env:ANIX_VERSION or log in with 'gh auth login'."
}

function Download-ReleaseAssets([string]$DestDir, [string]$ArchiveName) {
    $baseUrl = "https://github.com/$Repo/releases/download/$Version"
    $archiveDest = Join-Path $DestDir $ArchiveName
    $sumsDest = Join-Path $DestDir "SHA256SUMS.txt"

    # 1. Public direct download
    try {
        Invoke-WebRequest -Uri "$baseUrl/$ArchiveName" -OutFile $archiveDest -UseBasicParsing
        Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsDest -UseBasicParsing
        return
    } catch {
        Remove-Item -Force -ErrorAction SilentlyContinue $archiveDest, $sumsDest
    }

    # 2. Authenticated `gh` CLI fallback
    if (Get-Command gh -ErrorAction SilentlyContinue) {
        Write-Host "    Direct download unavailable; trying gh CLI ..."
        & gh release download $Version -R $Repo -p $ArchiveName -p "SHA256SUMS.txt" -D $DestDir --clobber
        if ($LASTEXITCODE -eq 0 -and (Test-Path $archiveDest) -and (Test-Path $sumsDest)) { return }
    }

    # 3. GitHub API token fallback
    if ($Token) {
        Write-Host "    Direct download unavailable; trying GitHub API token ..."
        $headers = @{ Authorization = "Bearer $Token"; Accept = "application/vnd.github+json"; "User-Agent" = "anix-installer" }
        $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/tags/$Version" -Headers $headers
        foreach ($name in @($ArchiveName, "SHA256SUMS.txt")) {
            $asset = $rel.assets | Where-Object { $_.name -eq $name } | Select-Object -First 1
            if (-not $asset) { throw "Asset '$name' not found in $Repo release $Version" }
            $dlHeaders = @{ Authorization = "Bearer $Token"; Accept = "application/octet-stream"; "User-Agent" = "anix-installer" }
            Invoke-WebRequest -Uri $asset.url -Headers $dlHeaders -OutFile (Join-Path $DestDir $name) -UseBasicParsing
        }
        return
    }

    throw "Failed to download $ArchiveName from $Repo ($Version). Ensure the release has a Windows build or set `$env:GITHUB_TOKEN."
}

function Verify-Sha256([string]$ArchivePath, [string]$SumsPath) {
    $fileName = Split-Path -Leaf $ArchivePath
    $expected = $null
    foreach ($line in (Get-Content -Path $SumsPath)) {
        $parts = ($line.Trim() -split "\s+", 2)
        if ($parts.Length -eq 2 -and $parts[1].TrimStart('*') -eq $fileName) {
            $expected = $parts[0].ToLowerInvariant()
            break
        }
    }
    if (-not $expected) { throw "Checksum entry for '$fileName' not found in SHA256SUMS.txt" }
    $actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for $fileName (expected $expected, got $actual)"
    }
}

function Install-Binary([string]$Src, [string]$Dst) {
    $parent = Split-Path -Parent $Dst
    if (-not (Test-Path $parent)) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    $tmp = Join-Path $parent (".$(Split-Path -Leaf $Dst).upd.$([guid]::NewGuid().ToString('N'))")
    Copy-Item -Path $Src -Destination $tmp -Force
    if (Test-Path $Dst) {
        $old = Join-Path $parent (".$(Split-Path -Leaf $Dst).old.$PID")
        Remove-Item -Force -ErrorAction SilentlyContinue $old
        try { Move-Item -Path $Dst -Destination $old -Force } catch {}
    }
    Move-Item -Path $tmp -Destination $Dst -Force
}

function Link-OrCopy([string]$Src, [string]$Dst) {
    $parent = Split-Path -Parent $Dst
    if (-not (Test-Path $parent)) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    Remove-Item -Force -ErrorAction SilentlyContinue $Dst
    try {
        New-Item -ItemType HardLink -Path $Dst -Target $Src | Out-Null
    } catch {
        Copy-Item -Path $Src -Destination $Dst -Force
    }
}

function Ensure-UserPath([string]$BinDir) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if ($userPath) { $entries = $userPath -split ';' | Where-Object { $_ -ne "" } }
    $normTarget = $BinDir.TrimEnd('\')
    $already = $entries | Where-Object { $_.TrimEnd('\') -ieq $normTarget }
    if (-not $already) {
        $newPath = if ($userPath) { "$BinDir;$userPath" } else { $BinDir }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "==> Added $BinDir to User PATH (restart terminal for new shells)"
    }
    $sessEntries = ($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $normTarget }
    if (-not $sessEntries) {
        $env:Path = "$BinDir;$env:Path"
    }
}

if (-not (Get-Command tar.exe -ErrorAction SilentlyContinue)) {
    throw "tar.exe not found. Windows 10 (1809+) or Windows 11 is required."
}

$Target = Get-AnixTarget
if (-not $Version) { $Version = Resolve-LatestVersion }
if ($Version -notlike "v*") { $Version = "v$Version" }

$Archive = "anix-$Version-$Target.tar.gz"
$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("anix-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    Write-Host "==> Installing Anix $Version ($Target)"
    Download-ReleaseAssets -DestDir $TmpDir -ArchiveName $Archive

    Write-Host "==> Verifying SHA-256 checksum ..."
    Verify-Sha256 -ArchivePath (Join-Path $TmpDir $Archive) -SumsPath (Join-Path $TmpDir "SHA256SUMS.txt")

    Write-Host "==> Extracting and installing into $Prefix ..."
    & tar.exe -xzf (Join-Path $TmpDir $Archive) -C $TmpDir
    if ($LASTEXITCODE -ne 0) { throw "tar.exe extraction failed with exit code $LASTEXITCODE" }

    $Stage = Join-Path $TmpDir "anix-$Version-$Target"
    if (-not (Test-Path (Join-Path $Stage "bin\anix.exe"))) {
        throw "Unexpected archive layout: missing $Stage\bin\anix.exe"
    }

    $BinDir = Join-Path $Prefix "bin"
    $LibexecDir = Join-Path $Prefix "libexec\anix"
    $ToolsDir = Join-Path $LibexecDir "tools"
    New-Item -ItemType Directory -Force -Path $BinDir, $LibexecDir, $ToolsDir | Out-Null

    Install-Binary (Join-Path $Stage "bin\anix.exe") (Join-Path $BinDir "anix.exe")
    foreach ($b in @("msh.exe", "anix-approve.exe", "anix-hook.exe", "anix-provider.exe")) {
        $src = Join-Path $Stage "libexec\anix\$b"
        if (Test-Path $src) { Install-Binary $src (Join-Path $LibexecDir $b) }
    }
    $provExe = Join-Path $LibexecDir "anix-provider.exe"
    if (Test-Path $provExe) {
        foreach ($alias in @("anix-provider-openai-responses.exe", "anix-provider-openai-compat.exe", "anix-provider-anthropic.exe")) {
            Link-OrCopy $provExe (Join-Path $LibexecDir $alias)
        }
    }
    $stageTools = Join-Path $Stage "libexec\anix\tools"
    if (Test-Path $stageTools) {
        Get-ChildItem -Path $stageTools -File | ForEach-Object {
            Install-Binary $_.FullName (Join-Path $ToolsDir $_.Name)
        }
    }

    $HooksDir = Join-Path $ConfigDir "hooks\pre-context.d"
    New-Item -ItemType Directory -Force -Path $ConfigDir, $AgentsDir, $HooksDir | Out-Null
    $hookExe = Join-Path $LibexecDir "anix-hook.exe"
    if (Test-Path $hookExe) {
        foreach ($hookName in @("10-agents-md.exe", "15-memory.exe", "20-skills.exe", "30-tips.exe")) {
            $dst = Join-Path $HooksDir $hookName
            if (-not (Test-Path $dst)) { Link-OrCopy $hookExe $dst }
        }
    }

    $configPath = Join-Path $ConfigDir "config.toml"
    if (-not (Test-Path $configPath)) {
        $starterConfig = @"
[defaults]
provider = "openai-responses"
model = "deepseek-v4.1-flash"
shell = "msh"
max_turns = 100
max_tokens = 256000
compact_threshold = 0.8
output = "reply"
stderr = "auto"

[providers.openai-responses]
bin = "anix-provider-openai-responses"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
# api_key = "sk-..."   # Optional static key (api_key_env takes precedence when set)
timeout_sec = 120
"@
        [System.IO.File]::WriteAllText($configPath, $starterConfig, [System.Text.UTF8Encoding]::new($false))
        Write-Host "==> Created starter config at $configPath"
    } else {
        Write-Host "==> Kept existing config at $configPath"
    }

    $agentDst = Join-Path $AgentsDir "bash.agent"
    if (-not (Test-Path $agentDst)) {
        $stageAgent = Join-Path $Stage "examples\bash.agent"
        if (Test-Path $stageAgent) {
            Copy-Item -Path $stageAgent -Destination $agentDst -Force
        }
        Write-Host "==> Installed default agent script at $agentDst"
    } else {
        Write-Host "==> Kept existing $agentDst"
    }

    if (-not $NoModifyPath) {
        Ensure-UserPath $BinDir
    }

    Write-Host ""
    Write-Host "Installed Anix successfully:"
    Write-Host "  $(& (Join-Path $BinDir 'anix.exe') --version)"
    Write-Host "  Binaries: $BinDir\anix.exe, $LibexecDir\*"
    Write-Host "  Config:   $configPath"
    Write-Host "  Agents:   $agentDst"
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  1. Set your provider base_url and API key in $configPath (or `$env:OPENAI_API_KEY = '...')"
    Write-Host "  2. Run: anix --doctor"
    Write-Host "  3. Try: anix `"$agentDst`" `"show disk usage`""
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TmpDir
}
