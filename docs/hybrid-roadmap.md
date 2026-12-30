# Hybrid runtime roadmap

This roadmap tracks work specific to npurun-hybrid. Upstream npurun functionality remains available unless a change is explicitly documented.

## Milestone 0 — Fork foundation

- [x] Establish the fork without replacing upstream code.
- [x] Update workspace ownership metadata.
- [x] Document platform/backend boundaries and memory-accounting rules.
- [x] Add npurun-memory with checked positional reads.
- [x] Add byte-bounded LRU chunk cache with pinned-buffer semantics.
- [x] Add synchronous and Tokio blocking-pool chunk-read APIs.
- [x] Add a shared physical-memory ledger with safety reserve, per-target quotas, and RAII allocation handles.
- [ ] Run formatting, clippy, and tests on Windows x64 and Windows ARM64.
- [ ] Add a small-file and multi-gigabyte sparse-file benchmark.

**Exit criteria:** the new crate passes CI and its cache never exceeds its configured capacity under tested insertion, eviction, and pinning scenarios.

## Milestone 1 — GGUF inventory and backend proof

- [ ] Add GGUF metadata inspection without loading tensor payloads.
- [ ] Build a tensor-to-file-range index with checked offsets and alignment.
- [ ] Report architecture, quantization, tensor sizes, context metadata, and estimated memory needs.
- [x] Add a process-supervised llama-server adapter and GGUF CLI entry points.
- [x] Add runtime device-listing through llama-server.
- [ ] Build llama.cpp for Snapdragon Windows and run an Adreno OpenCL smoke test on Snapdragon X Elite Windows ARM64.
- [ ] Keep the existing Genie path selectable and fully independent.

**Exit criteria:** inspect a GGUF model and execute a small model through the Adreno path with explicit device and CPU-fallback reporting.

## Milestone 2 — Bounded residency and prefetch

- [ ] Connect observed backend allocation and residency telemetry to the existing shared physical-memory budget.
- [ ] Add tensor/layer chunk plans using GGUF tensor offsets.
- [ ] Add bounded asynchronous prefetch and cancellation.
- [ ] Pin input chunks until backend transfer/compute completion.
- [ ] Add telemetry for cache hits, misses, evictions, pinned bytes, and disk throughput.
- [ ] Benchmark sequential and random reads on NVMe.

**Exit criteria:** demonstrate that host-side model residency stays within a configured cap during an actual model run.

## Milestone 3 — Larger-than-RAM inference

- [ ] Connect the npurun-memory storage pipeline to a GGML tensor loader that supports incremental weight staging.
- [ ] Verify the backend does not retain hidden full-model copies.
- [ ] Add KV-cache memory controls and quantized KV formats where supported.
- [ ] Add a model-size / RAM-fit estimator.
- [ ] Test models whose on-disk size exceeds available physical memory.
- [ ] Publish tokens/sec, time-to-first-token, disk bytes/token, cache hit rate, and peak resident memory.

**Exit criteria:** complete a generation with model weights larger than the configured resident-memory budget without OOM or silent fallback. Performance must be measured rather than assumed.

## Milestone 4 — Hexagon and hybrid placement

- [ ] Preserve Genie for Qualcomm-compiled Windows NPU bundles.
- [ ] Validate the Windows GGML Hexagon HTP backend and its signing/driver requirements.
- [ ] Investigate GGML Hexagon support on Linux/Android Snapdragon X platforms.
- [ ] Validate current QAIRT/driver support on the user's actual Surface installation.
- [ ] Define an operator capability matrix per device.
- [ ] Prototype layer-level placement only where weights and graph boundaries permit it.
- [ ] Synchronize shared allocations correctly and count physical memory once.
- [ ] Add device utilization and fallback telemetry.

**Exit criteria:** a reproducible benchmark shows which layers execute on which device, with no unreported CPU fallback.

## Milestone 5 — Automatic runtime

- [ ] Add backend auto-selection and explicit memory-budget controls.
- [ ] Estimate KV-cache, activation, staging, and runtime overhead before loading.
- [ ] Select safe prefetch depth from measured SSD throughput and available memory.
- [ ] Add an inspectable execution plan and explain why each device was selected.
- [ ] Expose metrics through CLI and HTTP health/metrics endpoints.

**Exit criteria:** automatic mode selects a valid execution plan, reports actual device use, and remains inside configured memory limits.

## Performance reporting rules

Every benchmark must record:

- exact laptop SoC, RAM capacity, OS build, GPU/NPU driver and runtime versions;
- model source, quantization, on-disk bytes, and context length;
- configured and measured resident-memory limits;
- device placement and any CPU fallback;
- cold and warm time-to-first-token;
- steady-state tokens/second;
- disk throughput and bytes read per generated token;
- KV-cache and staging-buffer sizes;
- power draw and thermal state when available.

Do not compare an NPU Genie bundle, a GGUF GPU run, and a CPU run unless the model, quantization, context, and sampling configuration are sufficiently equivalent.
