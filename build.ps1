# Run from any working directory with PowerShell 7.
[CmdletBinding()]
param(
    [switch]$Offline,
    [switch]$SkipTests
)

$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath $PSScriptRoot
try {
    $hostInfo = & rustc -vV
    if ($LASTEXITCODE -ne 0 -or $hostInfo -notcontains 'host: x86_64-pc-windows-msvc') {
        throw 'Use the x86_64-pc-windows-msvc Rust toolchain (1.88 or later).'
    }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (!(Test-Path -LiteralPath $vswhere)) {
        throw 'Install Visual Studio Build Tools with Desktop development with C++ and Windows SDK.'
    }
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -ne 0 -or !$vs) { throw 'MSVC x64 build tools not found.' }
    $vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
    $target = Join-Path $PSScriptRoot 'target'
    $hookDir = Join-Path $target 'build-hook'
    [IO.Directory]::CreateDirectory($hookDir) | Out-Null

    Write-Host 'Building x64 focus hook...'
    # Keep the compiler environment local to cmd, including when dot-sourced.
    $compile = 'call "' + $vcvars + '" && cl /nologo /utf-8 /LD /O2 /Fo:target\build-hook\focus_hook.obj tools\focus_hook.c /link /OUT:target\build-hook\focus_hook_v5.dll /IMPLIB:target\build-hook\focus_hook.lib user32.lib kernel32.lib'
    & $env:ComSpec /d /c $compile
    if ($LASTEXITCODE -ne 0) { throw "DLL build failed ($LASTEXITCODE)." }

    $flags = @('--release', '--locked', '--target-dir', $target)
    if ($Offline) { $flags += '--offline' }
    if (!$SkipTests) {
        & cargo test @flags
        if ($LASTEXITCODE -ne 0) { throw "Tests failed ($LASTEXITCODE)." }
    }
    & cargo build @flags --bin MuMuAlasWatchdog
    if ($LASTEXITCODE -ne 0) { throw "EXE build failed ($LASTEXITCODE)." }

    # Never package a whole build directory: it can contain local settings and logs.
    $files = @(
        (Join-Path $target 'release\MuMuAlasWatchdog.exe')
        (Join-Path $hookDir 'focus_hook_v5.dll')
        (Join-Path $PSScriptRoot 'config.example.yml')
    )
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = Join-Path $target 'MuMuAlasWatchdog-win-x64.zip'
    $pending = "$zip.$PID.tmp"
    try {
        $archive = [IO.Compression.ZipFile]::Open($pending, 'Create')
        try {
            foreach ($file in $files) {
                $item = Get-Item -LiteralPath $file
                if (!$item.Length) { throw "Empty package input: $file" }
                [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file, $item.Name) | Out-Null
            }
        } finally {
            $archive.Dispose()
        }
        if ([IO.File]::Exists($zip)) {
            # PowerShell converts plain $null to an empty string for this overload.
            [IO.File]::Replace($pending, $zip, [System.Management.Automation.Language.NullString]::Value)
        } else {
            [IO.File]::Move($pending, $zip)
        }
    } finally {
        if (Test-Path -LiteralPath $pending) { Remove-Item -LiteralPath $pending }
    }
    Write-Host "Package: $zip"
    Write-Host "SHA256:  $((Get-FileHash -LiteralPath $zip).Hash)"
} finally {
    Pop-Location
}
