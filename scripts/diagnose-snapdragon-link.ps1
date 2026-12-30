[CmdletBinding()]
param(
    [string]$OutputDirectory = (Join-Path $env:TEMP "npurun-arm64-link-diagnostic")
)

$ErrorActionPreference = "Stop"

function Write-Section {
    param([string]$Title)
    Write-Host ""
    Write-Host ("==== {0} ====" -f $Title) -ForegroundColor Cyan
}

function Show-Command {
    param([string]$Name)
    $command = Get-Command $Name -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($command) {
        Write-Host ("{0}: {1}" -f $Name, $command.Source)
    }
    else {
        Write-Host ("{0}: NOT FOUND" -f $Name) -ForegroundColor Yellow
    }
}

Write-Section "Visual Studio environment"
Write-Host ("VSCMD_VER: {0}" -f $env:VSCMD_VER)
Write-Host ("VSCMD_ARG_HOST_ARCH: {0}" -f $env:VSCMD_ARG_HOST_ARCH)
Write-Host ("VSCMD_ARG_TGT_ARCH: {0}" -f $env:VSCMD_ARG_TGT_ARCH)
Write-Host ("LIB: {0}" -f $env:LIB)
Write-Host ("INCLUDE: {0}" -f $env:INCLUDE)

Write-Section "Tool resolution"
Show-Command "clang.exe"
Show-Command "clang++.exe"
Show-Command "lld-link.exe"
Show-Command "link.exe"
Show-Command "mt.exe"
Show-Command "rc.exe"
Show-Command "llvm-lib.exe"

$ClangCommand = Get-Command clang.exe -ErrorAction Stop | Select-Object -First 1
$Clang = $ClangCommand.Source

Write-Section "Clang version"
& $Clang --version

Write-Section "Relevant PATH entries"
$env:PATH -split ";" |
    Where-Object { $_ -match "LLVM|Windows Kits|Visual Studio|VC\\Tools" } |
    ForEach-Object { Write-Host $_ }

Write-Section "ARM64 library checks"
$requiredLibraries = @(
    "kernel32.lib",
    "user32.lib",
    "vcruntime.lib",
    "libcmt.lib"
)
$libraryDirectories = @()
if (-not [string]::IsNullOrWhiteSpace($env:LIB)) {
    $libraryDirectories += $env:LIB -split ";"
}
$libraryDirectories = @($libraryDirectories | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -Unique)

foreach ($library in $requiredLibraries) {
    $foundAt = $null
    foreach ($directory in $libraryDirectories) {
        $searchDirectory = $directory.Trim('"')
        $candidate = Join-Path $searchDirectory $library
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $foundAt = $candidate
            break
        }
    }
    if ($foundAt) {
        Write-Host ("FOUND {0}: {1}" -f $library, $foundAt) -ForegroundColor Green
    }
    else {
        Write-Host ("MISSING {0} in LIB search paths" -f $library) -ForegroundColor Red
    }
}

Write-Section "Create short-path link test"
$OutputDirectory = [System.IO.Path]::GetFullPath($OutputDirectory)
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$Source = Join-Path $OutputDirectory "test.c"
$Object = Join-Path $OutputDirectory "test.obj"
$Executable = Join-Path $OutputDirectory "test.exe"
$LinkLog = Join-Path $OutputDirectory "link-output.txt"
Set-Content -LiteralPath $Source -Value "int main(void) { return 0; }" -Encoding Ascii

$compileArguments = @(
    "--target=arm64-pc-windows-msvc",
    "-march=armv8.7a+fp16+dotprod+i8mm",
    "-fvectorize",
    "-ffp-model=fast",
    "-flto",
    "-D_GNU_SOURCE",
    "-O0",
    "-D_DEBUG",
    "-D_DLL",
    "-D_MT",
    "-Xclang", "--dependent-lib=msvcrtd",
    "-g",
    "-Xclang", "-gcodeview",
    "-c", $Source,
    "-o", $Object
)

Write-Host "Compiling a trivial ARM64 object..."
& $Clang @compileArguments
$CompileExit = $LASTEXITCODE
Write-Host ("Compile exit code: {0}" -f $CompileExit)
if ($CompileExit -ne 0 -or -not (Test-Path -LiteralPath $Object -PathType Leaf)) {
    throw "The isolated Clang compile failed. See the diagnostics above."
}

$linkArguments = @(
    "--target=arm64-pc-windows-msvc",
    "-nostartfiles",
    "-nostdlib",
    "-march=armv8.7a+fp16+dotprod+i8mm",
    "-fvectorize",
    "-ffp-model=fast",
    "-flto",
    "-D_GNU_SOURCE",
    "-O0",
    "-D_DEBUG",
    "-D_DLL",
    "-D_MT",
    "-Xclang", "--dependent-lib=msvcrtd",
    "-g",
    "-Xclang", "-gcodeview",
    "-Xlinker", "/subsystem:console",
    "-fuse-ld=lld",
    "-v",
    $Object,
    "-o", $Executable,
    "-Xlinker", "/MANIFEST:EMBED",
    "-Xlinker", "/implib:$OutputDirectory\test.lib",
    "-Xlinker", "/pdb:$OutputDirectory\test.pdb",
    "-Xlinker", "/version:0.0",
    "-lkernel32",
    "-luser32",
    "-lgdi32",
    "-lwinspool",
    "-lshell32",
    "-lole32",
    "-loleaut32",
    "-luuid",
    "-lcomdlg32",
    "-ladvapi32",
    "-loldnames"
)

Write-Host ""
Write-Host "Linking with the same target, linker selection and Windows system libraries used by CMake..."
# Windows PowerShell 5.1 turns native stderr into ErrorRecord objects. Clang's
# -v trace is intentionally written to stderr, so temporarily use Continue to
# capture it without converting a successful native process into a terminating
# NativeCommandError. Preserve the actual process exit code immediately.
$PreviousErrorActionPreference = $ErrorActionPreference
try {
    $ErrorActionPreference = "Continue"
    $linkOutput = & $Clang @linkArguments 2>&1
    $LinkExit = $LASTEXITCODE
    $linkOutput | ForEach-Object { $_.ToString() } | Tee-Object -FilePath $LinkLog
}
finally {
    $ErrorActionPreference = $PreviousErrorActionPreference
}
Write-Host ("Link exit code: {0}" -f $LinkExit)
Write-Host ("Executable created: {0}" -f (Test-Path -LiteralPath $Executable -PathType Leaf))

Write-Section "Result"
Write-Host ("Source: {0}" -f $Source)
Write-Host ("Object: {0}" -f $Object)
Write-Host ("Output: {0}" -f $Executable)
Write-Host ("Full linker log: {0}" -f $LinkLog)
if ($LinkExit -ne 0) {
    Write-Host "The isolated link failed. Share the output from this script, especially the verbose linker invocation." -ForegroundColor Yellow
    exit $LinkExit
}

Write-Host "The isolated ARM64 link succeeded. The remaining CMake failure is likely in its generated try-compile command or CMake tool selection." -ForegroundColor Green
