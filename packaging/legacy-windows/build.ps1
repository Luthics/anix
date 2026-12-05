[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Win7', 'XP', 'Win9x')]
    [string]$Target,
    [string]$SdkRoot,
    [string]$Rust9xToolchain = 'anix-rust9x',
    [string]$Win9xCompiler = 'i686-w64-mingw32-clang.exe',
    [string]$Win9xCompatibilityObject,
    [string]$TargetDir,
    [switch]$Release,
    [ValidateRange(1, 16)]
    [int]$Jobs = 2
)

$ErrorActionPreference = 'Stop'

function Get-Win9xLinkObject {
    param([string]$Compiler, [string]$Prebuilt, [string]$BuildDirectory)

    $objectDirectory = Join-Path $BuildDirectory 'win9x-compat'
    [IO.Directory]::CreateDirectory($objectDirectory) | Out-Null
    $candidate = Join-Path $objectDirectory ('.' + [Guid]::NewGuid().ToString('N') + '.obj')
    try {
        if ($Prebuilt) {
            Copy-Item -LiteralPath $Prebuilt -Destination $candidate
        } else {
            $clang = (Get-Command -Name $Compiler -CommandType Application -ErrorAction Stop).Source
            $source = Join-Path $PSScriptRoot 'win9x-compat.c'
            & $clang -std=c11 -Wall -Wextra -Werror -Os -march=pentium -mno-sse -mno-sse2 -mno-mmx `
                -ffreestanding -fno-builtin -fno-stack-protector -c $source -o $candidate
            if ($LASTEXITCODE -ne 0) {
                throw "The Win9x compatibility compiler exited with status $LASTEXITCODE."
            }
        }

        # Cargo fingerprints the linker arguments. A content-based filename also
        # relinks after a change to this external object or its compiler options.
        $hash = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash
        $destination = Join-Path $objectDirectory ($hash + '.obj')
        try {
            [IO.File]::Move($candidate, $destination)
        } catch [IO.IOException] {
            if (-not [IO.File]::Exists($destination)) { throw }
        }
        $destination
    } finally {
        if ([IO.File]::Exists($candidate)) {
            [IO.File]::Delete($candidate)
        }
    }
}

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if (-not $TargetDir) {
    $TargetDir = Join-Path $PSScriptRoot ('target/legacy-' + $Target.ToLowerInvariant())
}

$buildEnvironment = @{
    CARGO_TARGET_DIR = [IO.Path]::GetFullPath($TargetDir)
    CARGO_PROFILE_DEV_DEBUG = '0'
    CARGO_PROFILE_DEV_INCREMENTAL = 'false'
}
$cargoArgs = @('build', '--locked', '--jobs', [string]$Jobs, '-p', 'anix-core', '-p', 'msh', '-p', 'anix-providers')
$profileDir = 'debug'
if ($Release) {
    $cargoArgs += '--release'
    $profileDir = 'release'
}

if ($Target -eq 'Win7') {
    # The Tier 3 target builds its standard library from the stable rust-src component.
    $gcc = (Get-Command gcc.exe -ErrorAction Stop).Source
    if ((& $gcc -dumpmachine) -ne 'x86_64-w64-mingw32') {
        throw 'Win7 requires an x86-64 MinGW-w64 GCC toolchain.'
    }
    $toolchain = 'stable'
    $rustTarget = 'x86_64-win7-windows-gnu'
    $buildEnvironment['RUSTC_BOOTSTRAP'] = '1'
    $buildEnvironment['CARGO_TARGET_X86_64_WIN7_WINDOWS_GNU_LINKER'] = $gcc
    $buildEnvironment['CC_x86_64_win7_windows_gnu'] = $gcc
    $cargoArgs += @('-Z', 'build-std=std,panic_abort')
} else {
    if (-not $SdkRoot) {
        throw "$Target requires -SdkRoot pointing to the xwin CRT and SDK directories."
    }
    $sdk = (Resolve-Path -LiteralPath $SdkRoot).Path
    $libraryPaths = @('crt/lib', 'sdk/lib/um', 'sdk/lib/ucrt')
    $hostLibraries = @($libraryPaths | ForEach-Object { Join-Path $sdk "$_/x86_64" })
    $guestLibraries = @($libraryPaths | ForEach-Object { Join-Path $sdk "$_/x86" })
    foreach ($path in $hostLibraries + $guestLibraries) {
        if (-not (Test-Path -LiteralPath $path -PathType Container)) {
            throw "Missing SDK library directory $path"
        }
    }

    $toolchain = $Rust9xToolchain
    $buildEnvironment['LIB'] = $hostLibraries -join ';'
    $buildEnvironment['CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER'] = 'rust-lld'
    $buildEnvironment['CARGO_PROFILE_DEV_PANIC'] = 'abort'

    $rustFlags = @(
        '-Ctarget-feature=+crt-static',
        '-Clink-arg=/DEBUG:NONE',
        '--cfg=getrandom_backend="windows_legacy"'
    )
    if ($Target -eq 'Win9x') {
        # Keep release builds non-LTO on Win9x so lld-link loads win9x-compat.obj
        # ahead of lazy import archive extraction from windows.0.52.0.lib.
        $buildEnvironment['CARGO_PROFILE_RELEASE_LTO'] = 'false'
        $compatibilityObject = Get-Win9xLinkObject -Compiler $Win9xCompiler `
            -Prebuilt $Win9xCompatibilityObject -BuildDirectory $buildEnvironment['CARGO_TARGET_DIR']
        $rustTarget = 'i586-rust9x-windows-msvc'
        $buildEnvironment['CARGO_TARGET_I586_RUST9X_WINDOWS_MSVC_LINKER'] = 'rust-lld'
        $rustFlags += @('-Clink-arg=/SUBSYSTEM:CONSOLE,4.0', '-Clink-arg=/OSVERSION:4.0', "-Clink-arg=$compatibilityObject")
        $cargoArgs += @('--features', 'anix-os/legacy-win9x')
    } else {
        $rustTarget = 'i686-rust9x-windows-msvc'
        $buildEnvironment['CARGO_TARGET_I686_RUST9X_WINDOWS_MSVC_LINKER'] = 'rust-lld'
        $rustFlags += @('-Zunicows=no', '-Clink-arg=/SUBSYSTEM:CONSOLE,5.01', '-Clink-arg=/OSVERSION:5.1')
    }
    $rustFlags += $guestLibraries | ForEach-Object { "-Clink-arg=/LIBPATH:$_" }
    $buildEnvironment['CARGO_ENCODED_RUSTFLAGS'] = $rustFlags -join [char]31
    $cargoArgs += '--no-default-features'
}

$previousEnvironment = @{}
Push-Location -LiteralPath $repoRoot
try {
    foreach ($entry in $buildEnvironment.GetEnumerator()) {
        $previousEnvironment[$entry.Key] = [Environment]::GetEnvironmentVariable($entry.Key, 'Process')
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Process')
    }
    & cargo "+$toolchain" @cargoArgs --target $rustTarget
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo exited with status $LASTEXITCODE."
    }
    Join-Path $buildEnvironment['CARGO_TARGET_DIR'] "$rustTarget/$profileDir"
} finally {
    foreach ($entry in $previousEnvironment.GetEnumerator()) {
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Process')
    }
    Pop-Location
}
