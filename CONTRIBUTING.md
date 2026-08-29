# Contributing to Lap

Thank you for your interest in contributing to **Lap**!
We welcome all kinds of contributions — bug reports, feature ideas, and code.

This document helps you get started and ensures contributions are efficient and aligned with the project.

---

## Project Philosophy

Lap follows a few core principles:

- **Consistency** – predictable and coherent UX
- **Simplicity** – avoid unnecessary complexity
- **Elegance** – clean and minimal design
- **Performance first** – must scale to large libraries (10k–100k+ files)

If a proposal conflicts with these principles, it is unlikely to be accepted.

---

## How to Contribute

### Reporting Bugs

Before opening an issue:

- Check existing issues
- Try the latest version

Please include:

- OS and version (macOS / Windows / Linux)
- Lap version
- Steps to reproduce
- Expected vs actual behavior
- Sample files (if relevant)

---

### Suggesting Features

- Clearly describe the **problem**, not just the solution
- Explain the **use case**
- Keep proposals aligned with project philosophy

---

### Submitting Code

#### Workflow

1. Fork the repository
2. Create a branch:
   ```bash
   git checkout -b feature/xxx
   ```
3. Make changes
4. Commit:
   ```bash
   git commit -m "feat: xxx"
   ```
5. Open a Pull Request

---

## Pull Request Guidelines

- Keep PRs **small and focused**
- Explain **what** and **why**
- Link related issues (e.g., `Fixes #123`)
- Add screenshots for UI changes
- Ensure the app builds and runs locally

---

## Coding Guidelines

### General

- Prefer clarity over cleverness
- Avoid unnecessary abstractions
- Keep changes minimal and focused

### Rust

- Use idiomatic Rust
- Avoid `panic!` in production paths
- Handle errors explicitly (`Result` / `Option`)

### Frontend (Vue)

- Use `<script setup>`
- Keep components small and composable
- Follow existing Tailwind conventions

---

## Performance & Stability

This is critical for Lap:

- Avoid performance regressions
- Test with large libraries if possible
- Be mindful of memory usage
- File scanning / thumbnail / DB changes require extra care

### Profiling with Perfetto

The standard development command starts both Vite and Rust through Tauri's
configured `beforeDevCommand`:

```bash
cargo tauri dev
```

Add the Perfetto feature plus the profiling Cargo profile when profiling both
parts together:

```bash
cargo tauri dev --features perfetto -- --profile profiling
```

To manage Vite separately and run only Rust/Tauri, use:

```bash
# Terminal 1
pnpm --dir src-vite dev

# Terminal 2: Rust/Tauri only
cd src-tauri
cargo run --profile profiling --no-default-features --features perfetto --color always --
```

To only build the profiled Rust target, run this from `src-tauri`:

```bash
cargo build --profile profiling --features perfetto
```

The app records an in-process trace and writes `lap-<process-id>.pftrace` in its
working directory when it exits cleanly. Set `LAP_PERFETTO_TRACE` to choose a
different output path, then open the file in [Perfetto UI](https://ui.perfetto.dev/).
On Windows, the Visual Studio C++ build tools are sufficient; Clang is not
required. A local `perfetto-sdk-sys` patch guards Clang-only warning flags when
Cargo selects MSVC.
Cargo profiles cannot activate features themselves, so profiling commands must
specify both `--profile profiling` and `--features perfetto`. Tauri dev disables
its default `custom-protocol` feature, so the app loads the Vite server at
`http://localhost:3580`. The `perfetto` feature also enables the WebView
developer tools. Instrumentation is compiled as no-ops in ordinary dev and
release builds.

RAW preview requests are represented by a `Queued` slice on a process-scoped
custom track. The worker ends that slice on dequeue and immediately follows it
with a `Processing` slice on the same request track. Processing is also emitted
as a `raw_preview` slice on the worker thread, and a flow connects the queued
request to that thread slice. The `RAW preview queue depth` counter shows
scheduler pressure over time. `Lap CPU (% of one logical core)` samples the
process's total CPU consumption every 200 ms; 100% represents one fully busy
logical core, so multi-threaded work can exceed 100%. It measures aggregate
process demand rather than identifying which cores Windows scheduled it on.
Other zones remain thread-scoped slices and must not cross an `.await` or move
between threads.

The local LibRaw checkout also has temporary, feature-gated worker markers for
its coarse OpenMP work: compressed RAF blocks, CR3 planes and row-conversion
workers, Panasonic stripes, AHD/X-Trans tiles, and wavelet-denoise workers.
These appear in the `libraw_omp` category on the native OpenMP thread that did
the work, with `omp_thread`, `team_size`, and (where meaningful) `work_item`
annotations. `LAP_PERFETTO` is only defined while building the `perfetto`
feature, so the bridge and its native calls compile away in ordinary builds.

---

## What Not to Do

- Large, unfocused PRs
- Breaking existing workflows without discussion
- Adding heavy dependencies without strong justification

---

## 💬 Communication

- Be respectful and constructive
- Discuss before large changes
- Feedback is always welcome

---

## Recognition

All contributions are appreciated.  
Active contributors may be invited to become long-term collaborators.

---

Thanks for helping make Lap better ❤️
