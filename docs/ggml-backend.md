# llama.cpp / GGML backend integration

## Integration choice

The first GGUF backend is a supervised external `llama-server` process, not a static C++ link into Rust. llama.cpp is a large CMake/C++ project with its own Qualcomm OpenCL and Hexagon SDK setup. Keeping it as a separately built executable avoids mixing its native toolchain and SDK requirements with the existing Rust/QNN workspace.

The Rust adapter lives in `crates/npurun-ggml`:

- constructs arguments without invoking a shell, so paths containing spaces remain one argument;
- validates the model path and memory-related options;
- starts llama-server with inherited diagnostic output and kill-on-drop semantics;
- can stop and reap the process;
- exposes `npurun gguf-devices`, which delegates to llama-server's device enumeration;
- exposes `npurun gguf-serve`, which runs a GGUF model and presents llama-server's OpenAI-compatible API.

This is a process integration. It does not copy llama.cpp tensors into the Rust `npurun-memory` cache, and does not merge llama-server's internal scheduler with Genie.

## Current upstream llama.cpp capability snapshot

The integration was checked against llama.cpp commit `e5a20b0c0a5a891c64dcd2b03514d39d8821fbe6` on 30 December 2026. Relevant upstream files:

- [Snapdragon Windows build guide](https://github.com/ggml-org/llama.cpp/blob/e5a20b0c0a5a891c64dcd2b03514d39d8821fbe6/docs/backend/snapdragon/windows.md)
- [Snapdragon build presets](https://github.com/ggml-org/llama.cpp/blob/e5a20b0c0a5a891c64dcd2b03514d39d8821fbe6/docs/backend/snapdragon/CMakeUserPresets.json)
- [llama-server arguments](https://github.com/ggml-org/llama.cpp/blob/e5a20b0c0a5a891c64dcd2b03514d39d8821fbe6/tools/server/README.md)
- [Model loader lazy-read implementation](https://github.com/ggml-org/llama.cpp/blob/e5a20b0c0a5a891c64dcd2b03514d39d8821fbe6/src/llama-model-loader.cpp)

That source snapshot includes a native Windows ARM64 Snapdragon preset with both `GGML_OPENCL=ON` and `GGML_HEXAGON=ON`. The Windows guide documents OpenCL SDK 2.3.2 and Hexagon SDK 6.7.0.0 as the trimmed SDK package versions for its then-current build profile. Check the current upstream toolchain manifest before installing because SDK versions evolve.

## Build the llama.cpp sidecar

On a native Windows-on-Snapdragon machine, install the C++ prerequisites from the upstream Windows guide: **Visual Studio 2026 (18.x) with MSVC ARM64 standard/runtime libraries, a Windows SDK with ARM64 UM libraries and UCRT, and the Windows Driver Kit**, plus LLVM/Clang, CMake, Git and Python (used by the Qualcomm SDK installer), the Adreno OpenCL SDK and (for HTP) the Hexagon SDK. Clang is the compiler, but it relies on the Visual Studio and Windows SDK libraries to link Windows executables.

In Visual Studio Installer, select the **Desktop development with C++** workload and make sure the latest MSVC ARM64/ARM64EC build tools, a Windows 11 SDK (including ARM64 libraries and UCRT), and the Windows Driver Kit are installed. The helper checks for Clang, LLD, Visual Studio 2026, the MSVC ARM64 runtime libraries, Windows SDK tools, and the ARM64/UCRT libraries before configuring llama.cpp.

**The Windows helper intentionally overrides upstream's Ninja generator with NMake Makefiles.** Your diagnostics proved that a direct ARM64 Clang/LLD link succeeds, while Ninja's generated `cmd.exe /C "cd . && ... && cd ."` invocation fails on this machine. NMake uses CMake's makefile link-script path instead of that Ninja command wrapper. The helper also passes the discovered `mt.exe`, `rc.exe`, and make-program paths explicitly to CMake and resolves LLVM/SDK paths to Windows 8.3 short paths where available. It launches CMake itself through its short path too, because CMake embeds its own executable path in generated NMake custom-command rules (for example, the `cmake -E make_directory` rules used by the OpenCL kernel bundle). The helper inspects generated makefiles after configuration and stops with a specific instruction if CMake expanded that path back to a spaced `Program Files` path.

NMake builds serially. When `jom.exe` is available on `PATH`, the helper automatically selects CMake's **NMake Makefiles JOM** generator and builds in parallel using the requested `-Jobs` count. JOM is optional; the standard Visual Studio Build Tools installation provides NMake.

To enable parallel compilation, download the [latest stable JOM binary from the Qt Project](https://download.qt.io/official_releases/jom/jom.zip), extract `jom.exe` into a directory such as `C:\Tools\jom`, and add that directory to the current ARM64 Developer PowerShell session:

```powershell
$env:PATH = "C:\Tools\jom;$env:PATH"
Get-Command jom.exe
```

The helper detects JOM automatically and uses the requested `-Jobs` count (defaults to the detected logical processor count). Without JOM, it uses ordinary NMake serially. The serial fallback is the simplest first attempt that avoids the Ninja shell issue; JOM can be added when you want the build to use multiple cores.

The build must also run inside the Visual Studio ARM64 developer environment. From a normal PowerShell window, initialize it with the Visual Studio launcher (the helper will stop with this command if the environment is not active):

```powershell
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products * -property installationPath
& "$vs\Common7\Tools\Launch-VsDevShell.ps1" -Arch arm64 -SkipAutomaticLocation
```

Keep using that same PowerShell window. Verify that `$env:VSCMD_ARG_TGT_ARCH` is `arm64`, `$env:LIB` and `$env:INCLUDE` are populated, and `Get-Command mt.exe` succeeds. The manifest and resource compilers are part of the Windows SDK toolchain. The helper now checks for both and passes their explicit short paths, plus the selected ARM64 make-program path, to CMake.

From the npurun-hybrid repository root, use the pinned build helper:

```powershell
.\scripts\build-llama-snapdragon.ps1 -Backend OpenCL
```

The helper clones llama.cpp at the reviewed commit into the ignored `third_party/llama.cpp` directory, installs the pinned Snapdragon user presets, and configures/builds/installs the native Windows ARM64 target directly with CMake and NMake (or JOM if installed). It does not invoke the upstream Ninja-based Windows build wrapper. The installed package is written to the parent repository's ignored `target/llama.cpp-snapdragon` directory, outside the vendored source checkout, so repeated builds do not mark llama.cpp as locally modified. The first run can stop after cloning if the SDK environment is not installed yet. In that case, install the OpenCL SDK using the pinned upstream setup helper:

```powershell
python .\third_party\llama.cpp\scripts\snapdragon\setup-sdk.py --opencl
```

Open a new PowerShell window so the SDK environment variables are loaded, then rerun the npurun build helper. The upstream setup helper supports a combined SDK install with:

```powershell
python .\third_party\llama.cpp\scripts\snapdragon\setup-sdk.py --hexagon --opencl
```

The isolated linker diagnostic remains available for future compiler or SDK regressions. Run it from the same ARM64 Developer PowerShell session if a direct compile/link check is needed:

```powershell
git pull --ff-only
.\scripts\diagnose-snapdragon-link.ps1
```

It compiles a trivial ARM64 object in a short temporary path, links it directly with LLD, then compares direct linking with several `cmd.exe` invocation forms. It also prints the resolved tools, ARM64 library lookup results, and separate logs for each test.

The OpenCL-only build is the least disruptive first hardware check: it validates the Adreno SDK and does not require enabling Windows test-signing. After it builds, run the installed `llama-server.exe --list-devices` and check that the Adreno GPU is enumerated.

The dual-backend build uses the standard Snapdragon preset (OpenCL + Hexagon):

```powershell
.\scripts\build-llama-snapdragon.ps1 -Backend Dual
```

**Windows Hexagon warning:** upstream documents that HTP Ops libraries must be included in a signed catalog, and its Windows setup requires a trusted signing certificate plus Windows test-signing for the development driver path. The Adreno OpenCL backend does not require this. Test-signing changes Windows boot security state and may require Secure Boot changes; do not enable it merely to get the GPU path working. Follow the current upstream guide and understand the security implications before attempting HTP.

Once the executable is built and installed, either put `llama-server.exe` on `PATH` or pass its full path to npurun. The helper prints the installed executable path when it succeeds.

## Build a GGUF-only npurun CLI (no QNN SDK)

The standard CLI build enables the inherited Genie backend by default. That path needs a real QAIRT installation in `QNN_SDK_ROOT`; the stub bindings emitted without the SDK are intentionally not usable by the Genie wrapper.

For a GGUF/Adreno-only executable, disable default features. The resulting CLI retains `gguf-devices` and `gguf-serve`, while the Genie commands report that Genie support was not compiled in:

```powershell
cargo build --release -p npurun-cli --no-default-features
```

To build the combined Genie + GGUF CLI when QAIRT is installed:

```powershell
cargo build --release -p npurun-cli --features genie
```

## Run it from npurun

```powershell
# Check which backends this particular llama-server build detects.
npurun gguf-devices

# Run a GGUF model with llama.cpp's automatic layer fitting.
npurun gguf-serve "D:\Models\model.gguf" --gpu-layers -1 --load-mode mmap --lazy-mode auto

# The backend ID is the text before the colon in gguf-devices output.
# Example: GPUOpenCL: Qualcomm(R) Adreno(TM) X1-85 GPU
npurun gguf-serve "D:\Models\model.gguf" --device GPUOpenCL --gpu-layers -1

# Disable template-level chain-of-thought for models that otherwise
# spend the entire output budget in the reasoning channel.
npurun gguf-serve "D:\Models\model.gguf" --device GPUOpenCL --gpu-layers -1 --reasoning off

# Print all llama.cpp diagnostics while checking GPU placement.
npurun gguf-serve "D:\Models\model.gguf" --device GPUOpenCL --gpu-layers -1 --reasoning off --log-verbosity 5

# Reduce KV-cache memory for long contexts when the model supports it.
npurun gguf-serve "D:\Models\model.gguf" --cache-type-k q8_0 --cache-type-v q8_0 --ctx-size 8192
```

The `--log-verbosity` option is passed through to llama.cpp and accepts values 0–5:
0 generic output, 1 errors, 2 warnings, 3 info (default), 4 trace, and 5 debug.
Use 5 when checking backend initialization and layer placement. It can produce
substantially more output than the default, so return to 3 for normal use.

The `--device` value is the backend ID on the left side of the colon in `npurun gguf-devices` output (for this build, `GPUOpenCL`). The text after the colon is the device description and is not accepted as the backend ID. With a single Adreno device, `GPUOpenCL` selects that device explicitly.

The `--reasoning` option accepts `auto` (default), `on`, or `off` and is passed through to llama.cpp. Some chat templates default to extended reasoning; on those models, a short output budget can be consumed entirely by reasoning, leaving `message.content` empty. Use `--reasoning off` when you want a direct answer, or keep `auto` for models where reasoning is desired.

The GGUF API listens on `http://127.0.0.1:11436` by default. It is a llama-server API, not the existing Genie-backed `npurun serve` listener. It provides the OpenAI-compatible endpoints documented by llama.cpp.

For non-loopback hosts, set a private API key in the parent process environment first:

```powershell
$env:LLAMA_API_KEY = "replace-with-a-long-random-secret"
npurun gguf-serve "D:\Models\model.gguf" --host 0.0.0.0
```

The Rust adapter refuses a non-loopback bind if `LLAMA_API_KEY` is absent or empty. It inherits the environment so the secret is not placed in the child process argument list. Do not expose the listener to an untrusted network.

## What mmap and lazy mode actually mean

The upstream llama.cpp loader supports:

- `--load-mode mmap`: map model file contents into the process address space instead of eagerly copying every tensor into separate heap buffers. Mapped pages are still subject to the OS memory manager and can contribute to physical memory pressure.
- `--lazy-mode auto`: read on demand only for tensor types marked by the model architecture and above llama.cpp's automatic size threshold.
- `--lazy-mode on`: enable on-demand row reads for all tensors marked by the model architecture. It still requires mmap.

This is useful for architectures with specifically supported lazy tensors (for example marked embedding tables), but it is not an all-purpose streamed-weights implementation. Ordinary dense transformer matrices may still need to be resident or offloaded into backend buffers. Therefore, the first milestone is Adreno/HTP execution and memory measurement, not promising arbitrary dense models larger than RAM.

## Validation checklist

- [ ] Build OpenCL-only llama-server on native Windows ARM64.
- [x] Confirm `llama-server --list-devices` reports `GPUOpenCL` / Adreno X1-85 on the Snapdragon X test machine.
- [x] Run the Qwen3.5-9B Q4_0 GGUF model through the OpenAI-compatible API and verify a successful generated response.
- [ ] Capture verbose OpenCL logs and confirm Adreno device/kernel initialization plus the exact `offloaded N/N layers to GPU` count.
- [ ] Record GPU layer count, host memory, GPU buffer use, TTFT and steady-state decode tokens/sec.
- [ ] Build the dual OpenCL + Hexagon configuration separately.
- [ ] Verify HTP device registration, signed Ops package and actual HTP execution.
- [ ] Compare Adreno-only, Hexagon-only and CPU-only on the same model, quantisation and context.
- [ ] Measure peak resident memory for models both smaller and larger than available RAM.
- [ ] Only then decide whether the GGML loader needs a custom connection to `npurun-memory`.

