[CmdletBinding()]
param(
    [ValidateSet("OpenCL", "Dual")]
    [string]$Backend = "OpenCL",

    [string]$SourceDirectory = (Join-Path $PSScriptRoot "..\third_party\llama.cpp"),

    [ValidateRange(1, 256)]
    [int]$Jobs = [Environment]::ProcessorCount
)

$ErrorActionPreference = "Stop"

$RepositoryUrl = "https://github.com/ggml-org/llama.cpp"
$PinnedCommit = "e5a20b0c0a5a891c64dcd2b03514d39d8821fbe6"
$SourceDirectory = [System.IO.Path]::GetFullPath($SourceDirectory)
$ParentDirectory = Split-Path -Parent $SourceDirectory

function Invoke-NativeCommand {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath,

        [Parameter(Mandatory = $true)]
        [string[]]$Arguments
    )

    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw ("Command failed with exit code {0}: {1} {2}" -f $LASTEXITCODE, $FilePath, ($Arguments -join ' '))
    }
}

$Git = Get-Command git -ErrorAction SilentlyContinue
if (-not $Git) {
    throw "Git was not found on PATH. Install Git for Windows ARM64 and reopen PowerShell."
}

$Python = Get-Command python -ErrorAction SilentlyContinue
if (-not $Python) {
    throw "Python was not found on PATH. Install Python 3.10+ and reopen PowerShell."
}

$CMake = Get-Command cmake -ErrorAction SilentlyContinue
if (-not $CMake) {
    throw "CMake was not found on PATH. Install CMake and reopen PowerShell."
}

$Ninja = Get-Command ninja -ErrorAction SilentlyContinue
if (-not $Ninja) {
    throw "Ninja was not found on PATH. Install it with 'winget install --id Ninja-build.Ninja -e', then close and reopen PowerShell and verify with 'ninja --version'."
}
Invoke-NativeCommand -FilePath $Ninja.Source -Arguments @("--version")

# Clang is the compiler, but the Windows ARM64 link still depends on the
# MSVC runtime and Windows SDK libraries supplied by Visual Studio.
$Clang = Get-Command clang -ErrorAction SilentlyContinue
if (-not $Clang) {
    throw "Clang was not found on PATH. Install the LLVM/Clang package and reopen PowerShell."
}
$LlvmBin = Split-Path -Parent $Clang.Source
$LldLink = Join-Path $LlvmBin "lld-link.exe"
if (-not (Test-Path -LiteralPath $LldLink -PathType Leaf)) {
    $LldCommand = Get-Command lld-link -ErrorAction SilentlyContinue
    if (-not $LldCommand) {
        throw "lld-link.exe was not found beside clang.exe or on PATH. Repair the LLVM installation and ensure the LLVM linker tools are installed."
    }
}

$VsWhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path -LiteralPath $VsWhere -PathType Leaf)) {
    throw "Visual Studio 2026 is required for the native Windows ARM64 link. Install Visual Studio 2026 (Community or Pro) with Desktop development with C++, MSVC ARM64 libraries, the Windows SDK/UCRT and Windows Driver Kit, then rerun this script."
}

$VsInstall = (& $VsWhere -latest -products * -property installationPath | Select-Object -First 1)
$VsVersionText = (& $VsWhere -latest -products * -property installationVersion | Select-Object -First 1)
if ([string]::IsNullOrWhiteSpace($VsInstall) -or [string]::IsNullOrWhiteSpace($VsVersionText)) {
    throw "Visual Studio was not found by vswhere. Install Visual Studio 2026 with the C++ ARM64 components required by llama.cpp."
}
try {
    $VsVersion = [version]$VsVersionText
}
catch {
    throw "Could not parse the Visual Studio installation version '$VsVersionText'."
}
if ($VsVersion.Major -lt 18) {
    throw "The pinned Snapdragon build requires Visual Studio 2026 (18.x) or newer; detected $VsVersionText at $VsInstall. Update Visual Studio and install its ARM64 C++ components."
}

# The upstream toolchain uses clang.exe with the MSVC ABI. Merely having the
# libraries installed is not enough: Clang/LLD also need the VS developer
# environment (LIB, INCLUDE, Windows SDK tools) in the current process.
if (-not [string]::IsNullOrWhiteSpace($env:VSCMD_VER) -and
    $env:VSCMD_ARG_TGT_ARCH -ne "arm64") {
    throw "A Visual Studio developer environment is already active for target '$($env:VSCMD_ARG_TGT_ARCH)'. Open a fresh PowerShell window and rerun this helper so it can initialize the ARM64 environment."
}

if ([string]::IsNullOrWhiteSpace($env:VSCMD_VER)) {
    $VsDevShell = Join-Path $VsInstall "Common7\Tools\Launch-VsDevShell.ps1"
    if (-not (Test-Path -LiteralPath $VsDevShell -PathType Leaf)) {
        throw "Visual Studio's Launch-VsDevShell.ps1 was not found at $VsDevShell. Repair the Visual Studio installation."
    }

    Write-Host "Initializing Visual Studio ARM64 developer environment..." -ForegroundColor Cyan
    & $VsDevShell -VsInstallPath $VsInstall -Arch arm64
    if (-not $?) {
        throw "Visual Studio could not initialize its ARM64 developer environment. Launch 'Developer PowerShell for VS 2026' manually and retry."
    }
}

if ($env:VSCMD_ARG_TGT_ARCH -ne "arm64") {
    throw "Visual Studio developer environment did not select ARM64 (VSCMD_ARG_TGT_ARCH='$($env:VSCMD_ARG_TGT_ARCH)'). Launch Developer PowerShell for VS 2026 with -Arch arm64."
}
if ([string]::IsNullOrWhiteSpace($env:LIB) -or [string]::IsNullOrWhiteSpace($env:INCLUDE)) {
    throw "Visual Studio's ARM64 developer environment did not populate LIB and INCLUDE. Repair the Desktop development with C++ workload."
}

$ManifestTool = Get-Command mt.exe -ErrorAction SilentlyContinue
if (-not $ManifestTool) {
    throw "mt.exe (the Windows SDK manifest tool) was not found after initializing Visual Studio. Install a Windows 11 SDK with ARM64 tools in Visual Studio Installer."
}
Write-Host ("Visual Studio ARM64 environment ready; manifest tool: {0}" -f $ManifestTool.Source) -ForegroundColor Green

$MsvcLibRoot = Join-Path $VsInstall "VC\Tools\MSVC"
$MsvcArm64LibsFound = $false
if (Test-Path -LiteralPath $MsvcLibRoot -PathType Container) {
    $MsvcVersions = Get-ChildItem -LiteralPath $MsvcLibRoot -Directory -ErrorAction SilentlyContinue
    foreach ($MsvcVersion in $MsvcVersions) {
        $Arm64LibDir = Join-Path $MsvcVersion.FullName "lib\arm64"
        if ((Test-Path -LiteralPath (Join-Path $Arm64LibDir "vcruntime.lib") -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $Arm64LibDir "libcmt.lib") -PathType Leaf)) {
            $MsvcArm64LibsFound = $true
            break
        }
    }
}
if (-not $MsvcArm64LibsFound) {
    throw "Visual Studio was found, but its MSVC ARM64 runtime libraries are missing. In Visual Studio Installer, modify the VS 2026 installation and add the latest MSVC ARM64/ARM64EC build tools."
}

$WindowsKitLibRoot = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\Lib"
$WindowsKitArm64LibsFound = $false
if (Test-Path -LiteralPath $WindowsKitLibRoot -PathType Container) {
    $WindowsKitVersions = Get-ChildItem -LiteralPath $WindowsKitLibRoot -Directory -ErrorAction SilentlyContinue
    foreach ($WindowsKitVersion in $WindowsKitVersions) {
        $KitUmArm64 = Join-Path $WindowsKitVersion.FullName "um\arm64\kernel32.lib"
        $KitUcrtArm64 = Join-Path $WindowsKitVersion.FullName "ucrt\arm64\ucrt.lib"
        if ((Test-Path -LiteralPath $KitUmArm64 -PathType Leaf) -and
            (Test-Path -LiteralPath $KitUcrtArm64 -PathType Leaf)) {
            $WindowsKitArm64LibsFound = $true
            break
        }
    }
}
if (-not $WindowsKitArm64LibsFound) {
    throw "The Windows SDK ARM64 libraries or UCRT are missing. In Visual Studio Installer, add a Windows 11 SDK that includes ARM64 UM libraries and UCRT. The expected files are um\arm64\kernel32.lib and ucrt\arm64\ucrt.lib under Windows Kits\10\Lib."
}

if (-not (Test-Path -LiteralPath $SourceDirectory -PathType Container)) {
    New-Item -ItemType Directory -Path $ParentDirectory -Force | Out-Null
    Write-Host "Cloning llama.cpp into $SourceDirectory" -ForegroundColor Cyan
    Invoke-NativeCommand -FilePath $Git.Source -Arguments @(
        "clone",
        "--filter=blob:none",
        $RepositoryUrl,
        $SourceDirectory
    )
}
elseif (-not (Test-Path -LiteralPath (Join-Path $SourceDirectory ".git"))) {
    throw "SourceDirectory exists but is not a Git checkout: $SourceDirectory"
}

$Origin = & $Git.Source -C $SourceDirectory remote get-url origin
if ($LASTEXITCODE -ne 0) {
    throw "Could not read the origin URL from $SourceDirectory."
}
$NormalizedOrigin = $Origin.Trim().TrimEnd("/")
if ($NormalizedOrigin.EndsWith(".git", [System.StringComparison]::OrdinalIgnoreCase)) {
    $NormalizedOrigin = $NormalizedOrigin.Substring(0, $NormalizedOrigin.Length - 4)
}
if ($NormalizedOrigin -ne $RepositoryUrl) {
    throw "The existing checkout has an unexpected origin ($Origin). Expected $RepositoryUrl."
}

$WorkingTree = @(& $Git.Source -C $SourceDirectory status --porcelain --untracked-files=all)
if ($LASTEXITCODE -ne 0) {
    throw "Could not inspect the llama.cpp working tree."
}

# A clone created by an earlier version of this helper used --no-checkout.
# Git reports every tracked file as an unstaged deletion in that state. Only
# treat the tree as uninitialized when every status entry is exactly such a
# deletion; any edit, staged change, or untracked file still stops the build.
$IsUninitializedWorkingTree = ($WorkingTree.Count -gt 0)
if ($IsUninitializedWorkingTree) {
    foreach ($Entry in $WorkingTree) {
        if ($Entry -notmatch '^ D ') {
            $IsUninitializedWorkingTree = $false
            break
        }
    }
}

if ($WorkingTree.Count -gt 0 -and -not $IsUninitializedWorkingTree) {
    throw "The llama.cpp checkout has local changes. Commit or stash them before running this build script."
}
if ($IsUninitializedWorkingTree) {
    Write-Host "Initializing the existing llama.cpp clone (no working tree was checked out)." -ForegroundColor Yellow
}

Write-Host "Fetching pinned llama.cpp revision $PinnedCommit" -ForegroundColor Cyan
Invoke-NativeCommand -FilePath $Git.Source -Arguments @(
    "-C", $SourceDirectory, "fetch", "--depth", "1", "origin", $PinnedCommit
)
if ($IsUninitializedWorkingTree) {
    Invoke-NativeCommand -FilePath $Git.Source -Arguments @(
        "-C", $SourceDirectory, "checkout", "--force", "--detach", $PinnedCommit
    )
}
else {
    Invoke-NativeCommand -FilePath $Git.Source -Arguments @(
        "-C", $SourceDirectory, "checkout", "--detach", $PinnedCommit
    )
}

$BuildScript = Join-Path $SourceDirectory "scripts\snapdragon\build.py"
if (-not (Test-Path -LiteralPath $BuildScript -PathType Leaf)) {
    throw "The pinned llama.cpp checkout does not contain scripts\snapdragon\build.py."
}


if ($Backend -eq "OpenCL" -or $Backend -eq "Dual") {
    if ([string]::IsNullOrWhiteSpace($env:OPENCL_SDK_ROOT) -or
        -not (Test-Path -LiteralPath $env:OPENCL_SDK_ROOT -PathType Container)) {
        throw ("OPENCL_SDK_ROOT is not set. Run python `"{0}\scripts\snapdragon\setup-sdk.py`" --opencl, then open a new PowerShell window." -f $SourceDirectory)
    }
}

if ($Backend -eq "Dual") {
    $requiredHexagonPaths = @(
        @{ Name = "HEXAGON_SDK_ROOT"; Value = $env:HEXAGON_SDK_ROOT; Kind = "Directory" },
        @{ Name = "HEXAGON_TOOLS_ROOT"; Value = $env:HEXAGON_TOOLS_ROOT; Kind = "Directory" },
        @{ Name = "HEXAGON_HTP_CERT"; Value = $env:HEXAGON_HTP_CERT; Kind = "File" },
        @{ Name = "WINDOWS_SDK_BIN"; Value = $env:WINDOWS_SDK_BIN; Kind = "Directory" }
    )

    foreach ($entry in $requiredHexagonPaths) {
        $pathType = if ($entry.Kind -eq "File") { "Leaf" } else { "Container" }
        if ([string]::IsNullOrWhiteSpace($entry.Value) -or
            -not (Test-Path -LiteralPath $entry.Value -PathType $pathType)) {
            throw "$($entry.Name) is missing or invalid. Follow the upstream Snapdragon Windows guide before selecting -Backend Dual."
        }
    }

    Write-Warning "Dual mode builds Adreno OpenCL and Hexagon HTP. The HTP Ops package must be signed and trusted; Windows test-signing may be required. This script will not change BCD, Secure Boot, or certificate stores."
}

$BuildArguments = @(
    $BuildScript,
    "--target", "windows",
    "--jobs", $Jobs.ToString()
)
if ($Backend -eq "OpenCL") {
    $BuildArguments += "--opencl-only"
}

Write-Host "Building llama.cpp for native Snapdragon Windows ($Backend)..." -ForegroundColor Cyan
Push-Location $SourceDirectory
try {
    Invoke-NativeCommand -FilePath $Python.Source -Arguments $BuildArguments
}
finally {
    Pop-Location
}

$InstallRoot = Join-Path $SourceDirectory "pkg-windows\llama.cpp"
$Server = Get-ChildItem -LiteralPath $InstallRoot -Filter "llama-server.exe" -File -Recurse |
    Select-Object -First 1

if (-not $Server) {
    throw "Build completed, but llama-server.exe was not found under $InstallRoot."
}

Write-Host ""
Write-Host "llama-server build completed:" -ForegroundColor Green
Write-Host ("  {0}" -f $Server.FullName)
Write-Host ""
Write-Host "Check devices with:" -ForegroundColor Cyan
Write-Host ('  npurun gguf-devices --server-exe "{0}"' -f $Server.FullName)
Write-Host ""
Write-Host "Run a model with:" -ForegroundColor Cyan
Write-Host ('  npurun gguf-serve "D:\Models\model.gguf" --server-exe "{0}" --gpu-layers -1' -f $Server.FullName)
