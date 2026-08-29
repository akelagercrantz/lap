# Proposal: improving Lap performance and RAW preview decoding

Status: discussion draft

## Motivation and scope

Lap performs several expensive operations concurrently. An album scan walks the
filesystem, reads metadata, generates thumbnails, updates the database, and may
generate search embeddings. At the same time, the user can browse the library,
request a full-screen preview, edit an image, or start another background
operation.

These operations currently use a mixture of Tokio tasks, blocking workers,
per-album semaphores, dedicated threads, and native libraries with their own
threading behavior. Each mechanism is reasonable in isolation, but Lap has no
single process-wide view of how much CPU work is active, which work matters most
to the user, or how much work is waiting. This creates three related risks:

- expensive interactive work can compete with album indexing and feel much
  slower than necessary;
- independent concurrency limits and internally threaded native libraries can
  oversubscribe the machine and make the UI or desktop unresponsive;
- producers can create work faster than consumers complete it, increasing
  memory use and causing delayed bursts of CPU, I/O, database, and UI activity.

RAW preview generation makes the first problem particularly visible. On an
Intel i7-8700K, decoding a Fujifilm RAF can take more than 40 seconds when
LibRaw's internal concurrency is not enabled. LibRaw can parallelize parts of
this work when compiled with OpenMP, but adding another source of threads
without coordinating it with Lap's existing work could worsen the other two
problems.

The goal of this proposal is therefore broader than enabling OpenMP. It is to
give Lap a predictable concurrency model that:

1. uses available hardware effectively while preserving capacity for the UI
   and operating system;
2. gives interactive previews priority over background processing;
3. keeps running and in-memory scheduled work within explicit process-wide
   bounds;
4. integrates LibRaw OpenMP as a controlled resource rather than an independent
   scheduler.

The proposed work is split into three reviewable PRs: first establish bounded
process-wide execution, then add explicit priority scheduling, and finally
enable and tune OpenMP for interactive RAW previews.

## Current model and experimental path

Lap currently combines several forms of concurrency:

- Tauri/Tokio asynchronous tasks;
- Tokio's blocking pool for synchronous CPU and I/O work;
- per-album semaphores for normal thumbnails, heavy thumbnails, and embeddings;
- dedicated or ad hoc native threads in some subsystems;
- internal parallelism in native libraries such as FFmpeg and ONNX Runtime;
- in the experimental branch, an OpenMP team inside LibRaw.

The experiments progressed in stages, with each stage exposing a different part
of the problem.

**1. Enable OpenMP for LibRaw.** The first experiment simply enabled LibRaw's
internal OpenMP parallelism. This substantially changed the resource profile of
a RAW preview: one Lap task could fan out across many OpenMP worker threads. At
the same time, Tokio continued running album scanning and thumbnail generation
according to Lap's existing limits. The two systems had no shared budget and
could collectively saturate the CPU, causing UI freezes. They also competed as
peers even though their importance was not equal: when the user is waiting for
a full-screen preview, background thumbnails should not receive the same claim
on the machine.

**2. Deprioritize background threads.** The next experiment investigated
lowering the operating-system quality-of-service or scheduling class of
thumbnail work. This was not a cohesive solution across Windows, macOS, and
Linux, and it spread policy into platform-specific thread management. It also
made correctness harder to reason about: low-priority code can hold a database
or application lock needed by high-priority work, creating priority inversion.
Changing thread priority would not bound queued work or reliably control native
worker threads created by OpenMP either.

**3. Pause thumbnail generation cooperatively.** The simpler experiment was to
stop starting new thumbnail and embedding stages while a preview was pending or
running, then resume them after a short cooldown. This gave the preview a clear
claim on CPU resources without relying on OS-specific priorities. Work already
running was allowed to complete because LibRaw and started blocking closures
cannot be safely preempted.

The filesystem scan itself was intentionally left running. Directory traversal
and basic file discovery are largely I/O-bound and should be able to make
progress while the user browses previews. Scanning and thumbnail decoding are
different kinds of work and should not have to stop together.

**4. The pause exposed an existing queue problem.** Although thumbnail
execution stopped, the scan continued creating one thumbnail future for every
file it discovered. Those futures accumulated behind the pause and semaphore
gates. When previewing ended, the backlog resumed and produced another UI
freeze. Before the pause existed, scanning and thumbnail execution happened at
similar rates, so the unbounded scheduling was much less visible.

The current branch contains several useful mechanisms produced during this
work:

- LibRaw and its C++ shim are compiled with OpenMP on Windows, Linux, and macOS.
  The macOS prototype uses Homebrew `libomp` and statically links its archive.
- LibRaw metadata and thumbnail operations explicitly use one OpenMP thread,
  while an interactive RAW preview receives most available logical CPUs, with
  some capacity reserved for the UI.
- RAW/TIFF previews use a dedicated decoder thread and a bounded four-request
  LIFO queue. Duplicate requests share a decode, a reused pending preview can be
  promoted, old speculative requests can be superseded, and completed previews
  are cached.
- New thumbnail and embedding stages are paused while a preview request exists,
  followed by a 750 ms cooldown. Work already running is allowed to finish.
- A newer local iteration adds a process-wide thumbnail semaphore and Perfetto
  instrumentation, including queue depth, CPU use, LibRaw stages, and selected
  OpenMP work.

These experiments establish that the native integration and the desired UI
semantics are feasible. They should not be proposed as one merge, however. The
branch currently mixes platform build changes, scheduling policy, frontend
preloading, album lifecycle fixes, and profiling infrastructure.

## What the experiments revealed

The main issue is unbounded in-memory admission during an album scan. The walker
indexes each file and immediately spawns a `process_thumbnail_task` into a
`JoinSet`. The set is drained only after directory traversal finishes. The
per-album and global semaphores limit how many thumbnail decodes can run, but
they do not limit how many Tokio tasks, paths, and processing records can wait.

Before background pausing, production and consumption happened at similar
rates, which hid this behavior. During a preview, traversal and metadata work
continue while thumbnail futures accumulate behind several gates. When the
preview and cooldown end, Lap drains the backlog, producing the observed CPU,
I/O, database, event, and memory pressure. The newer global thumbnail semaphore
limits the number of simultaneous decodes, so it reduces the burst, but it does
not bound the queue or provide backpressure to the scanner.

Other limitations are important:

- Each album creates its own processing budget. Concurrent scans can therefore
  exceed the intended process-wide limit.
- Scan thumbnails acquire a per-album permit, then a global permit, then wait at
  the pause gate. Layered gates make capacity and lock ordering hard to reason
  about and do not express priority.
- A fair semaphore is FIFO, not a priority scheduler. Older background waiters
  can remain ahead of a newly visible thumbnail after a preview finishes.
- The pause guard is acquired before the preview cache lookup and is used for
  all backend preview types. Even a cache hit starts the cooldown; rapid
  browsing can repeatedly delay background progress without doing expensive
  work.
- Pending RAW requests also hold pause guards. The preview queue is bounded,
  but a sequence of slow requests can starve background work for a long time.
- Only selected thumbnail and embedding paths observe the gate. Face indexing,
  similarity work, FFmpeg, and other CPU consumers may still compete with an
  OpenMP decode.
- Some non-RAW preview decoders still execute synchronous work directly inside
  an async task.
- Once a `spawn_blocking` closure has started, Tokio cannot abort it. Aborting
  the surrounding async task is therefore not equivalent to releasing the CPU
  resource.

The conclusion is that pausing is a useful experiment in priority, but it is
not a scheduling model. Lap needs bounded queues, one owner of CPU admission,
and a clean separation between filesystem discovery and CPU-heavy processing.

## Proposed model

Introduce a process-wide media-work coordinator. Producers submit small job
descriptors to bounded queues; the coordinator decides what may start. The job
itself still runs through `spawn_blocking` or a dedicated native worker, so this
can be introduced without replacing Tokio.

| Class | Examples | Policy |
| --- | --- | --- |
| Interactive | current full-screen preview, edit preview | lowest latency; may use a multi-thread LibRaw grant |
| Visible | thumbnails requested by the current viewport | ahead of scan work; duplicate requests coalesce |
| Background | scan and folder-sync thumbnails | bounded in-memory window; refill from indexed state |
| Opportunistic | embeddings, face/similarity indexing | runs only from remaining capacity; aged to avoid starvation |

The coordinator should have these properties:

**Bounded admission.** Capacity is reserved before creating or retaining a
processing task. Queue size must remain a small function of the configured
worker count, never of album size or preview duration. This does not require
stopping filesystem discovery whenever thumbnail execution pauses. The scanner
can persist that a file needs a thumbnail, as it already does through indexed
file state, while the coordinator pulls only a bounded window of those records
into memory. Alternatively, a producer may await queue space at a deliberate
pipeline boundary. In either design, Lap must not retain one waiting future per
discovered file.

**Separate discovery from processing.** Directory traversal, basic metadata,
and database indexing should be allowed to progress with their own modest I/O
limit while thumbnail decoding is paused. CPU-heavy metadata paths should still
go through the coordinator. A durable “needs processing” state allows scanning
to finish without turning every outstanding thumbnail into a live Tokio task;
the scheduler can refill its bounded queue in batches as capacity becomes
available.

**Process-wide capacity.** Start with
`std::thread::available_parallelism()` as a portable estimate, reserve UI
headroom, and allow later tuning. The value is only an estimate: it does not
describe heterogeneous cores, system load, NUMA, or every VM/container limit.
The coordinator, rather than each album, owns the budget.

**Priority selected before capacity.** Maintain separate bounded queues and let
one dispatcher choose the next job. Do not put jobs of different priorities
directly into one semaphore wait queue, and avoid `acquire_many` as the priority
mechanism: Tokio semaphores are fair, so a large request at the front can block
smaller requests behind it.

**Weighted jobs.** A serial thumbnail normally costs one CPU token. A RAW
preview costs the number of OpenMP threads granted to it. Heavy video/RAW jobs
can also have conservative limits. The weights are an admission estimate, not
an assertion that every decoder uses a fixed amount of CPU.

**Non-preemptive work with a short horizon.** Lap cannot safely interrupt a
LibRaw call or a started blocking closure. On an interactive request, stop
admitting background work immediately and let the small, bounded set already
running finish. Keep heavy-background concurrency low so this delay is bounded.
If measurements require it, allow a small, explicitly bounded transient overlap
rather than an unbounded burst.

**Promotion, coalescing, and cancellation.** Preserve the experimental RAW
queue's useful semantics. A speculative next-image request can be promoted when
it becomes current; duplicate thumbnail/preview work shares one result; obsolete
pending work is removed before it starts. Cancellation is cooperative between
jobs. Capacity for a started blocking job remains charged until its closure
really exits.

**Simple resource ordering.** Never hold an album/database lock while awaiting
coordinator admission, and never re-enter the coordinator while holding such a
lock. The dispatcher should be the only component that combines priority and
CPU capacity. This substantially reduces deadlock and priority-inversion risk.

**Measured fairness.** Interactive jobs win immediately, but a bounded burst or
aging rule must eventually admit background work. Queue wait time, running
weight, cancellation outcome, and end-to-end latency should be observable.

OS thread priorities are not recommended. They differ by platform, require
privileges or platform code in some cases, do not reliably reprioritize OpenMP
worker threads, and do not solve unbounded queues.

## LibRaw and OpenMP

LibRaw enables internal parallel regions when built with OpenMP. The OpenMP
runtime is a second executor, so Lap must control when it runs and how large its
team may be.

The dedicated RAW decoder thread is a good boundary to retain. For each decode,
the coordinator grants `N` CPU tokens and the shim calls
`omp_set_num_threads(N)` before entering LibRaw. OpenMP defines this setting for
subsequent parallel regions of the current task, which is why setting it on the
stable caller thread is preferable to a process-global environment variable.
Only one interactive RAW decode should be active initially. Metadata and scan
thumbnails should continue to request one OpenMP thread.

The default `N` should be selected by benchmark rather than simply using every
logical CPU. The current prototype reserves two logical CPUs on machines with
more than four, which gives ten threads on the test i7-8700K when all twelve
logical CPUs are available to the process. RAW processing may be limited by
memory bandwidth, and Chromium, Tokio, the OS, and native codecs still need
capacity. A conservative cap may produce nearly the same latency with better
system responsiveness.

OpenMP must be treated as a platform capability:

- Windows: validate MSVC `/openmp` behavior and the `vcomp` runtime in packaged
  builds.
- Linux: validate both x86-64 and AArch64 packaging with `libgomp` and the
  project's supported distributions.
- macOS: decide whether Homebrew `libomp` is an acceptable build dependency,
  verify Intel/Apple Silicon and universal builds, and review static-link
  licensing and package behavior.
- Other or unsupported toolchains: keep a serial LibRaw fallback. A build-time
  feature and a runtime diagnostic/kill switch make regressions recoverable.

The temporary Perfetto changes inside the LibRaw submodule are useful for
experimentation but should not require Lap to maintain a LibRaw fork in the
shipping implementation.

## Proposed three-PR progression

### PR 1: bound and unify existing CPU work

No OpenMP and no priority policy yet.

- Add a process-wide execution limit for CPU-heavy media work.
- Replace the album scan's one-future-per-file `JoinSet` with a bounded
  processing window. Let cheap discovery continue by recording that a file
  still needs processing and refill the window in batches, rather than retaining
  an async task for every file. Apply backpressure only at deliberate pipeline
  boundaries.
- Split thumbnail and embedding admission so slow opportunistic work cannot
  retain all scan-processing slots.
- Route scan, folder-sync, protocol-regeneration, and other thumbnail producers
  through the same limit; remove redundant per-album CPU budgets.
- Ensure synchronous preview decoding runs off Tokio's async worker threads.
- Preserve cancellation accounting until a started blocking closure exits.
- Add lightweight queue-depth, wait-time, and in-flight metrics and regression
  tests for boundedness.

This PR directly fixes the backlog/freeze and is valuable independently.

### PR 2: add priority-aware coordination

- Replace the pause/cooldown gate and layered semaphores with bounded queues and
  a single dispatcher.
- Introduce the four work classes, promotion, coalescing, cancellation, job
  weights, and an aging/fairness rule.
- Integrate the bounded RAW preview queue with coordinator admission while
  keeping one active decoder.
- Audit lock ordering and migrate remaining CPU-heavy producers, particularly
  those that can overlap with full-screen browsing.
- Demonstrate that a preview requested during a scan starts after only the
  bounded set of already-running, non-preemptible jobs, and that no post-preview
  surge occurs.

### PR 3: enable OpenMP for interactive RAW previews

- Add reviewed Windows, Linux, and macOS build/link support plus a serial
  fallback and diagnostic switch.
- Pass the coordinator's granted token count to LibRaw for each preview;
  explicitly keep metadata and thumbnail calls single-threaded.
- Add CI/package checks for every supported target and document the new native
  dependency and licensing implications.
- Benchmark team sizes and choose conservative defaults. Keep OpenMP behind a
  feature or kill switch until the platform matrix is proven.

This ordering gives the maintainer three focused decisions: boundedness,
priority semantics, and native parallelism. It also prevents an OpenMP speedup
from masking an unsafe queue or creating a new oversubscription problem.

## Validation

Each PR should be tested on at least a low-core machine, the i7-8700K-class
machine, and a higher-core machine across Lap's supported operating systems.
The important scenarios are a new large album, rapid next/previous navigation,
cached and uncached previews, multiple albums, cancellation/removal, and app
shutdown.

Record cold RAW preview latency, preview queue wait, album throughput, maximum
pending jobs, process CPU, memory high-water mark, and visible UI stalls.
Acceptance should require a constant queue bound, no large CPU restart after a
preview, no orphaned capacity after cancellation, and a meaningful RAW latency
improvement without making the desktop unresponsive.

## Relevant upstream behavior

- [LibRaw build documentation](https://www.libraw.org/docs/Install-LibRaw.html)
  documents its OpenMP build option.
- [Tokio `spawn_blocking`](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html)
  documents the large default blocking-thread limit and the fact that started
  blocking tasks cannot be aborted.
- [Tokio `Semaphore`](https://docs.rs/tokio/latest/tokio/sync/struct.Semaphore.html)
  documents FIFO fairness and the head-of-line behavior of multi-permit waits.
- [Tokio bounded `mpsc`](https://docs.rs/tokio/latest/tokio/sync/mpsc/)
  provides backpressure if channels are used for coordinator admission.
- [Rust `available_parallelism`](https://doc.rust-lang.org/std/thread/fn.available_parallelism.html)
  documents why its result is an estimate rather than a full resource model.
- [OpenMP `omp_set_num_threads`](https://www.openmp.org/spec-html/5.1/openmpsu120.html)
  defines the per-current-task control used by the proposed shim boundary.
