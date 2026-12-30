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
$ProjectRoot = Split-Path -Parent $PSScriptRoot
$ProgramFilesX86 = [System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::ProgramFilesX86)

function Invoke-NativeCommand {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath,

        [Parameter(Mandatory = $true)]
        [string[]]$Arguments
    )

    Write-Host ("+ {0} {1}" -f $FilePath, ($Arguments -join " "))
    & $FilePath @Arguments
    $ExitCode = $LASTEXITCODE
    if ($ExitCode -ne 0) {
        throw ("Command failed with exit code {0}: {1} {2}" -f $ExitCode, $FilePath, ($Arguments -join " "))
    }
}

function Get-ShortPath {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path
    )

    $Buffer = New-Object System.Text.StringBuilder 32768
    $Length = [NpurunBuildShortPathNative]::GetShortPathName($Path, $Buffer, [uint32]$Buffer.Capacity)
    if ($Length -eq 0 -or $Length -ge $Buffer.Capacity) {
        throw "Could not obtain a Windows short path for '$Path'."
    }

    $Result = $Buffer.ToString()
    if ($Result -match '\s') {
        throw "The Windows short path for '$Path' still contains spaces ('$Result')."
    }

    return $Result
}

$Git = Get-Command git -ErrorAction SilentlyContinue
if (-not $Git) {
    throw "Git was not found on PATH. Install Git for Windows ARM64 and reopen PowerShell."
}

$CMake = Get-Command cmake.exe -ErrorAction SilentlyContinue
if (-not $CMake) {
    throw "CMake was not found on PATH. Install CMake and reopen PowerShell."
}

$NMake = Get-Command nmake.exe -ErrorAction SilentlyContinue
if (-not $NMake) {
    throw "NMake was not found on PATH. Open Developer PowerShell for Visual Studio 2026 with -Arch arm64 and ensure the MSVC ARM64 build tools are installed."
}
$Jom = Get-Command jom.exe -ErrorAction SilentlyContinue
$BuildGenerator = if ($Jom) { "NMake Makefiles JOM" } else { "NMake Makefiles" }

$Clang = Get-Command clang.exe -ErrorAction SilentlyContinue
$ClangPlusPlus = Get-Command clang++.exe -ErrorAction SilentlyContinue
if (-not $Clang -or -not $ClangPlusPlus) {
    throw "clang.exe and clang++.exe were not found on PATH. Install LLVM/Clang and reopen the ARM64 developer shell."
}
$LlvmBin = Split-Path -Parent $Clang.Source

if (-not ("NpurunBuildShortPathNative" -as [type])) {
    Add-Type -TypeDefinition @'
using System.Text;
using System.Runtime.InteropServices;
public static class NpurunBuildShortPathNative {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern uint GetShortPathName(string longPath, StringBuilder shortPath, uint bufferLength);
}
'@
}

$ShortLlvmBin = Get-ShortPath -Path $LlvmBin
if (-not (Test-Path -LiteralPath (Join-Path $ShortLlvmBin "clang.exe") -PathType Leaf) -or
    -not (Test-Path -LiteralPath (Join-Path $ShortLlvmBin "clang++.exe") -PathType Leaf)) {
    throw "The LLVM short path '$ShortLlvmBin' does not expose both clang.exe and clang++.exe."
}
$env:PATH = "$ShortLlvmBin;$env:PATH"
Write-Host ("Using quote-free LLVM compiler path: {0}" -f $ShortLlvmBin) -ForegroundColor Green

# CMake writes its own executable path into generated custom-command rules.
# NMake executes those rules through cmd.exe, so a CMake install under
# "Program Files" can hit the same nested-quote failure as Clang did earlier.
$ShortCMake = Get-ShortPath -Path $CMake.Source
if (-not (Test-Path -LiteralPath $ShortCMake -PathType Leaf)) {
    throw "The short path for CMake does not resolve to an executable: $ShortCMake"
}
Write-Host ("Using quote-free CMake executable path: {0}" -f $ShortCMake) -ForegroundColor Green

$LldLink = Join-Path $LlvmBin "lld-link.exe"
if (-not (Test-Path -LiteralPath $LldLink -PathType Leaf)) {
    throw "lld-link.exe was not found beside clang.exe. Repair the LLVM installation."
}

$VsWhere = Join-Path $ProgramFilesX86 "Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path -LiteralPath $VsWhere -PathType Leaf)) {
    throw "Visual Studio 2026 is required. Install Visual Studio 2026 Build Tools with Desktop development with C++, MSVC ARM64 libraries, and the Windows SDK/UCRT."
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
    throw "The pinned Snapdragon build requires Visual Studio 2026 (18.x) or newer; detected $VsVersionText at $VsInstall."
}

$VsDevShell = Join-Path $VsInstall "Common7\Tools\Launch-VsDevShell.ps1"
if (-not (Test-Path -LiteralPath $VsDevShell -PathType Leaf)) {
    throw "The Visual Studio developer-shell launcher was not found at $VsDevShell. Repair the Visual Studio installation."
}
if ([string]::IsNullOrWhiteSpace($env:VSCMD_VER)) {
    throw ("The Visual Studio ARM64 developer environment is not active. Open a fresh PowerShell window and run: & '{0}' -Arch arm64 -SkipAutomaticLocation. Then rerun this helper in that same window." -f $VsDevShell)
}
if ($env:VSCMD_ARG_TGT_ARCH -ne "arm64") {
    throw "The active Visual Studio developer environment targets '$($env:VSCMD_ARG_TGT_ARCH)', not ARM64. Open Developer PowerShell for VS 2026 with -Arch arm64."
}
if ([string]::IsNullOrWhiteSpace($env:LIB) -or [string]::IsNullOrWhiteSpace($env:INCLUDE)) {
    throw "Visual Studio's ARM64 developer environment did not populate LIB and INCLUDE. Repair the Desktop development with C++ workload."
}

$ManifestTool = Get-Command mt.exe -ErrorAction SilentlyContinue
$ResourceCompiler = Get-Command rc.exe -ErrorAction SilentlyContinue
if (-not $ManifestTool) {
    throw "mt.exe (the Windows SDK manifest tool) was not found on PATH. Install the Windows 11 SDK tools and open Developer PowerShell for VS 2026 again."
}
if (-not $ResourceCompiler) {
    throw "rc.exe (the Windows SDK resource compiler) was not found on PATH. Install the Windows 11 SDK tools and open Developer PowerShell for VS 2026 again."
}
$ShortManifestTool = Get-ShortPath -Path $ManifestTool.Source
$ShortResourceCompiler = Get-ShortPath -Path $ResourceCompiler.Source
$MakeProgram = if ($Jom) { $Jom.Source } else { $NMake.Source }
$ShortMakeProgram = Get-ShortPath -Path $MakeProgram
Write-Host ("Visual Studio ARM64 environment ready; mt.exe: {0}" -f $ShortManifestTool) -ForegroundColor Green
Write-Host ("CMake generator selected: {0}" -f $BuildGenerator) -ForegroundColor Green
if (-not $Jom) {
    Write-Warning "JOM was not found; NMake will build serially. Install JOM later to enable parallel NMake-compatible builds."
}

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
    throw "Visual Studio was found, but its MSVC ARM64 runtime libraries are missing. Add the latest MSVC ARM64/ARM64EC build tools in Visual Studio Installer."
}

$WindowsKitLibRoot = Join-Path $ProgramFilesX86 "Windows Kits\10\Lib"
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
    throw "The Windows SDK ARM64 libraries or UCRT are missing. Add a Windows 11 SDK with ARM64 UM libraries and UCRT."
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

# llama.cpp's Snapdragon build normally copies this user preset into the
# checkout root. It is intentionally untracked upstream; permit it only when
# its contents exactly match the pinned docs copy. Any user-edited variant is
# still treated as a local change and is never overwritten silently.
$GeneratedPresetStatus = "?? CMakeUserPresets.json"
if ($WorkingTree -contains $GeneratedPresetStatus) {
    $GeneratedPreset = Join-Path $SourceDirectory "CMakeUserPresets.json"
    $PinnedPreset = Join-Path $SourceDirectory "docs\backend\snapdragon\CMakeUserPresets.json"
    if ((Test-Path -LiteralPath $GeneratedPreset -PathType Leaf) -and
        (Test-Path -LiteralPath $PinnedPreset -PathType Leaf)) {
        $GeneratedHash = (Get-FileHash -LiteralPath $GeneratedPreset -Algorithm SHA256).Hash
        $PinnedHash = (Get-FileHash -LiteralPath $PinnedPreset -Algorithm SHA256).Hash
        if ($GeneratedHash -eq $PinnedHash) {
            $WorkingTree = @($WorkingTree | Where-Object { $_ -ne $GeneratedPresetStatus })
        }
        else {
            throw "CMakeUserPresets.json in the llama.cpp checkout differs from the pinned Snapdragon preset. Review or move it before rebuilding; the helper will not discard custom preset changes."
        }
    }
}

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

$PresetSource = Join-Path $SourceDirectory "docs\backend\snapdragon\CMakeUserPresets.json"
$PresetDestination = Join-Path $SourceDirectory "CMakeUserPresets.json"
if (-not (Test-Path -LiteralPath $PresetSource -PathType Leaf)) {
    throw "The pinned llama.cpp checkout is missing docs\backend\snapdragon\CMakeUserPresets.json."
}
$CopyPreset = -not (Test-Path -LiteralPath $PresetDestination -PathType Leaf)
if (-not $CopyPreset) {
    $SourceHash = (Get-FileHash -LiteralPath $PresetSource -Algorithm SHA256).Hash
    $DestinationHash = (Get-FileHash -LiteralPath $PresetDestination -Algorithm SHA256).Hash
    $CopyPreset = ($SourceHash -ne $DestinationHash)
}
if ($CopyPreset) {
    if (Test-Path -LiteralPath $PresetDestination -PathType Leaf) {
        $BackupDirectory = Join-Path ([System.IO.Path]::GetTempPath()) "npurun-hybrid-build-backups"
        New-Item -ItemType Directory -Path $BackupDirectory -Force | Out-Null
        $BackupPreset = Join-Path $BackupDirectory ("CMakeUserPresets.{0}.json" -f $DestinationHash.Substring(0, 12))
        Copy-Item -LiteralPath $PresetDestination -Destination $BackupPreset -Force
        Write-Warning "The existing CMakeUserPresets.json was backed up outside the llama.cpp checkout to $BackupPreset."
    }
    Copy-Item -LiteralPath $PresetSource -Destination $PresetDestination -Force
    Write-Host "Installed the pinned Snapdragon CMake user presets." -ForegroundColor Green
}

if ($Backend -eq "OpenCL" -or $Backend -eq "Dual") {
    if ([string]::IsNullOrWhiteSpace($env:OPENCL_SDK_ROOT) -or
        -not (Test-Path -LiteralPath $env:OPENCL_SDK_ROOT -PathType Container)) {
        $SetupCommand = 'python "{0}\scripts\snapdragon\setup-sdk.py" --opencl' -f $SourceDirectory
        throw ("OPENCL_SDK_ROOT is not set. Run {0}, then open a new PowerShell window." -f $SetupCommand)
    }

    $OpenClHeaders = Join-Path $env:OPENCL_SDK_ROOT "include\CL"
    $OpenClLibrary = Join-Path $env:OPENCL_SDK_ROOT "lib\OpenCL.lib"
    if (-not (Test-Path -LiteralPath $OpenClHeaders -PathType Container) -or
        -not (Test-Path -LiteralPath $OpenClLibrary -PathType Leaf)) {
        throw "OPENCL_SDK_ROOT exists, but does not contain include\CL and lib\OpenCL.lib. Reinstall the Adreno OpenCL SDK with setup-sdk.py --opencl."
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

$BuildDirectoryName = "build-windows-nmake"
$BuildDirectory = Join-Path $SourceDirectory $BuildDirectoryName
$CMakeCache = Join-Path $BuildDirectory "CMakeCache.txt"
if (Test-Path -LiteralPath $CMakeCache -PathType Leaf) {
    $CachedGenerator = Select-String -LiteralPath $CMakeCache -Pattern '^CMAKE_GENERATOR:INTERNAL=' |
        Select-Object -First 1
    if (-not $CachedGenerator -or $CachedGenerator.Line -ne ("CMAKE_GENERATOR:INTERNAL={0}" -f $BuildGenerator)) {
        Write-Warning ("Removing an existing build directory that was not configured with {0}." -f $BuildGenerator)
        Remove-Item -LiteralPath $BuildDirectory -Recurse -Force
    }
}

$CMakeArguments = @(
    "--preset=arm64-windows-snapdragon-release",
    "-G", $BuildGenerator,
    "-DCMAKE_MT:FILEPATH=$ShortManifestTool",
    "-DCMAKE_RC_COMPILER:FILEPATH=$ShortResourceCompiler",
    "-DCMAKE_MAKE_PROGRAM:FILEPATH=$ShortMakeProgram",
    "-DGGML_HEXAGON_HTP_DEBUG=OFF",
    "-DGGML_HEXAGON_STUB=OFF",
    "-B", $BuildDirectoryName
)
if ($Backend -eq "OpenCL") {
    $CMakeArguments += @(
        "-DGGML_HEXAGON=OFF",
        "-DGGML_OPENCL=ON"
    )
}

$BuildJobs = [Math]::Max(1, [Math]::Min($Jobs, [Environment]::ProcessorCount))
# Keep installed binaries outside the vendored llama.cpp Git checkout.
# The project root ignores /target, so subsequent builds do not dirty that checkout.
$InstallRoot = Join-Path $ProjectRoot "target\llama.cpp-snapdragon"

if ($Jom) {
    Write-Host ("Parallel build enabled through JOM ({0} jobs)." -f $BuildJobs) -ForegroundColor Green
}
else {
    $BuildJobs = 1
}

Write-Host ""
Write-Host ("Configuring llama.cpp for native Snapdragon Windows ($Backend) with {0}..." -f $BuildGenerator) -ForegroundColor Cyan
Push-Location $SourceDirectory
try {
    Invoke-NativeCommand -FilePath $ShortCMake -Arguments $CMakeArguments

    # CMake records the executable path in generated NMake rules. Confirm that
    # it retained the quote-free path before launching any compilation steps.
    $GeneratedMakeFiles = Get-ChildItem -LiteralPath $BuildDirectory -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -in @("Makefile", "Makefile2", "build.make") }
    $LongCMakeRule = $false
    foreach ($MakeFile in $GeneratedMakeFiles) {
        $Match = Select-String -LiteralPath $MakeFile.FullName -Pattern 'Program Files[/\\].*CMake[/\\].*cmake\.exe' -Quiet
        if ($Match) {
            $LongCMakeRule = $true
            break
        }
    }
    if ($LongCMakeRule) {
        throw "CMake regenerated NMake rules with its long Program Files path despite being launched through '$ShortCMake'. Install CMake to a path without spaces (for example C:\CMake) and rerun the helper."
    }

    Write-Host ""
    if ($Jom) {
        Write-Host "Compiling llama.cpp with $BuildJobs parallel job(s)..." -ForegroundColor Cyan
        Invoke-NativeCommand -FilePath $ShortCMake -Arguments @(
            "--build", $BuildDirectoryName, "--parallel", $BuildJobs.ToString()
        )
    }
    else {
        Write-Host "Compiling llama.cpp serially with NMake..." -ForegroundColor Cyan
        Invoke-NativeCommand -FilePath $ShortCMake -Arguments @(
            "--build", $BuildDirectoryName
        )
    }

    Write-Host ""
    Write-Host "Installing the llama.cpp package..." -ForegroundColor Cyan
    Invoke-NativeCommand -FilePath $ShortCMake -Arguments @(
        "--install", $BuildDirectoryName, "--prefix", $InstallRoot
    )
}
finally {
    Pop-Location
}

$Server = Get-ChildItem -LiteralPath $InstallRoot -Filter "llama-server.exe" -File -Recurse |
    Select-Object -First 1

if (-not $Server) {
    throw "Build and install completed, but llama-server.exe was not found under $InstallRoot."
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
