# Hybrid runtime architecture

## Project direction

npurun-hybrid is a development fork of [bpbonker/npurun](https://github.com/bpbonker/npurun). The fork keeps the upstream Qualcomm Genie/QNN path and the existing CLI, model registry, and OpenAI/Ollama-compatible server. New work is aimed at a second, general-purpose GGUF inference path using llama.cpp/GGML, with the goal of Adreno GPU execution and bounded disk-backed loading.

The intended first target is the Snapdragon X Elite / X Plus family, including the Surface Laptop 7 configuration with Adreno X1-85 and Hexagon v73. Other Snapdragon generations and operating systems must be validated separately.

## Non-negotiable design constraints

1. **Do not break the existing Genie backend.** Qualcomm precompiled context binaries remain a supported path. Genie owns its model loading, graph scheduling, and KV-cache implementation.
2. **Do not pretend a Genie context binary is a streamable GGUF model.** The current Genie API consumes precompiled Qualcomm bundles. It does not expose arbitrary per-layer weight injection through the wrapper used by npurun.
3. **Track shared physical memory once.** CPU, Adreno, and Hexagon use the system's shared LPDDR pool, but their runtimes have different allocation, import/export, synchronization, and address-space rules. A future scheduler must not count one genuinely shared allocation three times, nor assume every buffer is automatically zero-copy.
4. **Disk streaming is a capacity feature, not a bandwidth miracle.** A dense transformer generally consumes most weight tensors for every generated token. A model larger than RAM can run only if the execution backend can stage the required weights, but repeated SSD reads can make decode dramatically slower.
5. **KV cache and activations need explicit budgets.** Weight streaming alone does not make long context cheap. Context length, KV precision, batch size, scratch buffers, and accelerator reservations all compete for the same physical memory.
6. **Never silently claim acceleration.** A backend is reported as active only after its runtime successfully creates the device context and executes the relevant graph.

## Target architecture

```text
                    CLI / OpenAI API / Ollama API
                                |
                         npurun-core Engine
                                |
                     Backend selection layer
                  /             |              \
                 /              |               \
       Genie / QNN           GGUF backend
       (existing)            (llama-server)
          |              /       |       \
       Hexagon         Adreno  Hexagon   ARM CPU
       HTP             OpenCL    HTP     fallback
                             |
                    GGUF tensor/layer plan
                             |
                  Residency + prefetch manager
                             |
              +--------------+----------------+
              |                               |
        Shared LPDDR pool                 NVMe SSD
       bounded resident chunks       memory-map / ranged reads
```

### Backend responsibilities

| Backend | First intended platform | Role | Status |
|---|---|---|---|
| Genie / QNN | Windows ARM64 | Run Qualcomm-compiled QNN context bundles on Hexagon | Existing upstream path |
| GGUF + llama.cpp | Windows ARM64 | External llama-server process; Adreno OpenCL and Hexagon HTP when built and installed | Rust process adapter and CLI implemented; device runtime not yet verified here |
| GGUF + Hexagon | Linux / Android ARM64 | Investigate GGML Hexagon execution for compatible graphs | Separate platform investigation; not integrated |
| ARM CPU | Windows / Linux ARM64 | Fallback and operators not supported by accelerators | Planned for GGUF path |

The Adreno and Hexagon paths are not interchangeable. The current upstream llama.cpp Snapdragon Windows build can compile Adreno OpenCL and Hexagon HTP backends into the same sidecar, but each requires its own working driver/runtime and device enumeration. The original Genie backend remains independent. Windows HTP execution additionally depends on the signed HTP Ops package and driver policy; Adreno OpenCL does not require Windows test-signing. A future Linux Hexagon integration is a separate platform experiment.

## Memory model

The system has one physical shared LPDDR budget plus backend-specific constraints. The memory manager should distinguish:

- **Resident model pages:** weight chunks currently cached in system memory.
- **Pinned chunks:** immutable chunks currently held by an inference or transfer operation; pinned chunks cannot be evicted.
- **Staging buffers:** temporary buffers for upload, conversion, and DMA.
- **Activations and scratch:** per-layer execution memory.
- **KV cache:** persistent token history, independently budgeted and optionally quantized.
- **Runtime overhead:** Genie, QNN, OpenCL, driver, allocator, and process overhead.
- **Safety reserve:** memory intentionally left available for Windows/Linux, the desktop, and the model server.

Backend quotas are limits inside the same physical pool, not separate pools of RAM. If a physical allocation is imported by multiple devices, the ledger must account for its physical bytes once and separately track each backend's access/reference state.

The first implementation of this rule is MemoryBudget in npurun-memory. A reservation consumes physical capacity once and attaches to one target. Attaching the same reservation to Adreno or Hexagon adds that target's quota usage without increasing physical usage. The reservation is released when its final cloned handle is dropped. This is host-side accounting only: it does not allocate accelerator memory or prove that a backend imported the same physical pages without copying.

## Disk-backed loading

The first host-side primitive is the **npurun-memory** crate:

- **DiskFile** performs validated positional reads without mutating a shared file cursor.
- **DiskChunkReader** divides a file into fixed-size chunks and can read ranges spanning chunk boundaries.
- **ChunkCache** is byte-bounded LRU.
- Returning an **Arc byte buffer** pins a chunk. Eviction skips pinned chunks and fails explicitly if all resident chunks are in use.
- **read_chunk_async** moves blocking positional I/O to Tokio's blocking pool.

This is deliberately a storage primitive, not a claim that inference can already stream GGUF weights. It is not yet connected to GGML's tensor loader. The first GGUF backend integration instead supervises llama-server and uses the loader features already present in llama.cpp.

The current llama.cpp loader supports memory mapping and an architecture-marked lazy mode. Lazy mode reads selected tensor rows on demand and requires mmap; it does not mark every dense transformer matrix as lazy. Consequently, it is not a general guarantee that a dense GGUF larger than physical RAM can be decoded. The npurun-memory cache remains a separate foundation until a concrete GGML tensor loader can consume it safely.

### Planned prefetch pipeline

1. Parse the model's tensor metadata and map tensor ranges to file offsets.
2. Plan the order in which layers/tensors are consumed for a token.
3. Prefetch the next required chunks into a bounded host cache.
4. Keep the current layer's chunks pinned while the backend consumes them.
5. Upload or import chunks into accelerator-compatible buffers.
6. Release pins only after the backend signals that it no longer references the buffer.
7. Evict cold chunks while respecting the global budget and other live allocations.

The first implementation should prefer explicit ranged reads and a bounded cache. Memory mapping can be added as an alternative after measuring page-fault behaviour and verifying file-handle, alignment, and Windows ARM64 semantics. A mapped file does not itself provide an inference backend or guarantee that the OS will keep pages resident.

## Safety and correctness invariants

- Every file range uses checked arithmetic and is validated against the file length.
- A chunk cannot be evicted while a caller holds its pin.
- Cache memory never exceeds its configured byte capacity.
- An inability to evict is an explicit backpressure/error condition, never memory corruption.
- Backend allocations are released only after the backend confirms completion.
- Shared-memory accounting counts physical allocations once.
- CPU fallback is visible in diagnostics and benchmark output.
- No model is advertised as "larger-than-RAM capable" until a real inference test proves bounded residency on target hardware.

## Current implementation status

- [x] Forked from npurun and upstream Genie implementation retained.
- [x] Added a portable Rust storage/cache crate with positional reads, bounded LRU residency, pinned chunks, and async blocking-pool entry point.
- [x] Added a shared physical-memory ledger with per-target quotas and clone-safe RAII reservations.
- [ ] GGUF metadata and tensor-range planner.
- [x] Added a process-supervised llama-server adapter and GGUF CLI entry points.
- [x] Added runtime device-listing through llama-server.
- [ ] Build llama.cpp for Snapdragon Windows and run Adreno OpenCL device discovery on Snapdragon X Elite.
- [ ] Layer prefetch pipeline connected to actual inference.
- [ ] Verify the upstream GGML Hexagon HTP backend on Snapdragon X Windows; HTP Ops signing and driver policy must be validated separately.
- [ ] Hexagon backend investigation beyond Genie on Linux/Android.
- [ ] Hybrid placement and per-layer scheduling.
- [ ] End-to-end larger-than-RAM benchmark.

## Reference projects

- [llama.cpp](https://github.com/ggml-org/llama.cpp) — GGUF parsing, GGML graph execution, OpenCL and other accelerator backends.
- [GGML](https://github.com/ggml-org/ggml) — tensor graph and backend abstractions.
- [Qualcomm AI Engine Direct / QAIRT](https://www.qualcomm.com/developer/software/qualcomm-ai-engine-direct-sdk) — Qualcomm runtime and tooling.
- [npurun upstream](https://github.com/bpbonker/npurun) — Genie/QNN integration retained by this fork.
