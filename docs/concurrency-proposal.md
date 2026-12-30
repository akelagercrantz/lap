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

## Experiments in brief

Work on the
[`perf/raw-preview-openmp` experimental branch](https://github.com/akelagercrantz/lap/tree/perf/raw-preview-openmp)
tested several approaches:

- Enabling OpenMP by itself improved LibRaw's ability to use the CPU, but its
  worker threads competed freely with scanning and thumbnail work and could
  freeze the UI.
- Lowering the OS scheduling priority or QoS of thumbnail threads was difficult
  to apply consistently across platforms and introduced lock-related priority
  inversion risks.
- Cooperatively pausing CPU-heavy background stages gave previews the intended
  priority without platform-specific thread policy.
- Leaving filesystem discovery running during that pause exposed an unbounded
  queue: the scan kept creating thumbnail futures, which produced another burst
  of work when execution resumed.

The main lesson is that OpenMP cannot be added independently of Lap's scheduler.
Lap needs process-wide CPU admission and priority, while keeping I/O-oriented
discovery separate from CPU-heavy processing. The full experiment history and
the contents of the
[`perf/raw-preview-openmp` experimental branch](https://github.com/akelagercrantz/lap/tree/perf/raw-preview-openmp)
are described in the appendix.

## Current concurrency model

Lap currently combines several forms of concurrency:

- Tauri/Tokio asynchronous tasks;
- Tokio's blocking pool for synchronous CPU and I/O work;
- per-album semaphores for normal thumbnails, heavy thumbnails, and embeddings;
- dedicated or ad hoc native threads in some subsystems;
- internal parallelism in native libraries such as FFmpeg and ONNX Runtime.

These mechanisms do not share a process-wide CPU budget or a common definition
of priority. As a result, local limits can each be reasonable while their
combined demand is too high.

## Current scheduling limitations

The album walker indexes each file and immediately spawns a
`process_thumbnail_task` into a `JoinSet`. The set is drained only after
directory traversal finishes. Per-album semaphores limit how many thumbnail
decodes execute concurrently, but they do not limit how many Tokio tasks, paths,
and processing records wait in memory.

Other limitations follow from the same fragmented model:

- Each album creates its own processing budget, so concurrent scans can exceed
  the intended process-wide limit.
- Folder-sync, protocol-regeneration, scan, preview, and other CPU-heavy paths
  do not all pass through one admission point.
- Semaphores express capacity but not user-visible priority. Tokio's fair FIFO
  ordering is useful for equal work, but it cannot make a newly requested
  preview overtake already waiting background jobs.
- Native libraries may create their own worker threads after Lap admits a
  single outer job, so counting only Tokio tasks understates actual CPU demand.
- Some preview decoders perform synchronous work inside async tasks, which can
  occupy a Tokio worker that should remain available to drive other futures.
- Once a `spawn_blocking` closure starts, Tokio cannot abort it. Cancelling the
  surrounding async task therefore does not immediately stop CPU use or release
  the true processing capacity.

Lap consequently needs bounded queues, one owner of CPU admission, and a clean
separation between filesystem discovery and CPU-heavy processing.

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
worker count, never of album size or preview duration. Delaying CPU-heavy
thumbnail execution for interactive work does not require stopping filesystem
discovery. The scanner can persist that a file needs a thumbnail, as it already
does through indexed file state, while the coordinator pulls only a bounded
window of those records into memory. Alternatively, a producer may await queue
space at a deliberate pipeline boundary. In either design, Lap must not retain
one waiting future per discovered file.

**Separate discovery from processing.** Directory traversal, basic metadata,
and database indexing should be allowed to progress with their own modest I/O
limit even when CPU capacity is temporarily assigned elsewhere. CPU-heavy
metadata paths should still go through the coordinator. A durable “needs
processing” state allows scanning to finish without turning every outstanding
thumbnail into a live Tokio task; the scheduler can refill its bounded queue in
batches as capacity becomes available.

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

**Promotion, coalescing, and cancellation.** Preview navigation creates both
current-image and speculative next-image requests. When a speculative request
becomes current, the coordinator should promote it rather than submit duplicate
work. Requests for the same thumbnail or preview should share one result, and
obsolete pending work should be removed before it starts. Cancellation is
cooperative between jobs. Capacity for a started blocking job remains charged
until its closure really exits.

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

A dedicated RAW-preview executor with one long-lived caller thread provides a
clear boundary between Lap and the OpenMP runtime:

- serializing preview calls prevents two large OpenMP teams from running at the
  same time;
- the coordinator can grant `N` CPU tokens before the executor enters LibRaw;
- the shim can call `omp_set_num_threads(N)` on the same initiating thread for
  every decode, matching OpenMP's per-current-task control model;
- a stable caller gives OpenMP runtimes the opportunity to retain worker
  threads between decodes, although reuse is runtime-specific and must not be
  assumed for correctness;
- a small request queue can coalesce duplicate previews, promote the image that
  became current, and discard obsolete speculative work before it consumes CPU.

The executor does not decide global priority itself. It starts a decode only
after the process-wide coordinator grants capacity. Initially, only one
interactive RAW decode should be active. Metadata and scan-thumbnail calls to
LibRaw should explicitly request one OpenMP thread so that background work does
not create additional teams.

The default `N` should be selected by benchmark rather than simply using every
logical CPU. RAW processing may be limited by memory bandwidth, and Chromium,
Tokio, the OS, and native codecs still need capacity. A conservative cap may
produce nearly the same latency with better system responsiveness.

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

Detailed native profiling may require temporary LibRaw instrumentation during
development, but the shipping implementation should use upstream LibRaw and
must not require Lap to maintain a permanent fork solely for tracing.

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
- Keep cancellation accounting active until a started blocking closure exits.
- Add lightweight queue-depth, wait-time, and in-flight metrics and regression
  tests for boundedness.

This prevents an album-sized in-memory processing backlog and is valuable
independently of priority scheduling or OpenMP.

### PR 2: add priority-aware coordination

- Add bounded priority queues and a single dispatcher for CPU-heavy media work.
- Introduce the four work classes, promotion, coalescing, cancellation, job
  weights, and an aging/fairness rule.
- Add a bounded RAW-preview queue behind coordinator admission, initially with
  one active decoder.
- Audit lock ordering and migrate remaining CPU-heavy producers, particularly
  those that can overlap with full-screen browsing.
- Demonstrate that a preview requested during a scan starts after only the
  bounded set of already-running, non-preemptible jobs, and that background
  processing cannot restart as an uncontrolled surge.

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

## Appendix: experimentation narrative

The combined work-in-progress is available on the
[`perf/raw-preview-openmp` experimental branch](https://github.com/akelagercrantz/lap/tree/perf/raw-preview-openmp).
Not every intermediate approach remains in its code. The linked work is a record
of the investigation and includes profiling infrastructure and other WIP
changes; it is not intended to be merged as one PR.

### A.1 OpenMP without coordination

The investigation started with the narrowest performance change: compile
LibRaw and its C++ shim with OpenMP so that LibRaw's parallel regions could use
multiple cores. The build work covered MSVC OpenMP on Windows, `libgomp` on
Linux, and Homebrew `libomp` on macOS.

This allowed one RAW preview call to fan out from its calling thread into an
OpenMP team. Lap's existing Tokio work was unaware of that team and continued
to run scan thumbnails according to its own concurrency limits. A single Tokio
job therefore no longer represented a single thread of CPU demand. During an
album scan, OpenMP workers and thumbnail workers saturated the machine together
and caused UI freezes.

The result also exposed a policy problem. Background thumbnails and the preview
the user was actively waiting for competed equally for CPU time. Improving RAW
decode throughput alone was therefore insufficient; Lap needed to give the
interactive request a larger share of the available resources.

### A.2 OS scheduling priority and QoS

The next approach considered lowering the operating-system priority or QoS
class of thumbnail workers. The available APIs and their effects differed
across Windows, macOS, and Linux, while OpenMP could create workers outside the
thread-management code applying those settings.

Thread priority also interacts poorly with application locks. A low-priority
thumbnail task can hold a database, album, cache, or generation lock needed by
a high-priority preview-related task. The high-priority task then waits for work
that the OS has deliberately deprioritized: a classic priority inversion. Avoiding
that across all relevant locks would add substantial platform-specific and
correctness complexity without bounding the amount of pending work.

The experiment was therefore not developed into the proposed solution. Lap
should express priority when admitting jobs, before they acquire application
resources, rather than attempting to repair contention using OS thread policy.

### A.3 Cooperative background pause

The next implementation used an application-level pause. A preview request
increments an active-preview count. New thumbnail and embedding stages wait
while that count is non-zero and through a 750 ms cooldown after the final
preview completes. Work that has already entered a blocking closure is allowed
to finish because Tokio cannot abort it safely after it starts.

The scan itself deliberately continues. Filesystem traversal and basic discovery
are primarily I/O-oriented and can make useful progress while the CPU is devoted
to a preview. The desired separation is therefore:

- continue discovering and indexing files;
- temporarily stop starting CPU-heavy background processing;
- resume that processing at a controlled rate when interactive demand ends.

The implementation demonstrated that a cooperative policy can give previews
CPU headroom without platform-specific QoS. It also showed limitations of a
binary pause: every queued preview extends the pause, and acquiring the pause
guard before checking the preview cache means even a cache hit starts the
cooldown.

### A.4 Unbounded thumbnail scheduling

Pausing execution made an existing property of the album pipeline visible. For
every indexed file that needs processing, the walker spawns a
`process_thumbnail_task` into a `JoinSet`. It does not consume the set until
directory traversal is complete. While thumbnail execution is paused, the scan
can consequently create a live Tokio task for every discovered file.

When the preview and cooldown finish, those tasks begin draining through the
per-album semaphores. The accumulated CPU, filesystem, database, and frontend
event activity causes another period of poor responsiveness. Without the pause,
production and consumption had often advanced at similar rates, which made the
unbounded scheduling less obvious.

A later iteration added a process-wide thumbnail semaphore and acquired its
permit before waiting for background work to resume. That bounds simultaneous
thumbnail execution and prevents every waiter from entering the blocking pool
at once. It still does not bound the number of waiting Tokio tasks, and FIFO
semaphore order cannot prioritize a newly visible thumbnail over the older
backlog. This is why the proposal distinguishes bounded execution from bounded
in-memory admission.

### A.5 Other mechanisms evaluated

The
[`perf/raw-preview-openmp` experimental branch](https://github.com/akelagercrantz/lap/tree/perf/raw-preview-openmp)
also contains prototypes for several supporting mechanisms:

- A long-lived RAW decoder thread with additional stack space runs one preview
  at a time. Its queue holds at most four active or pending requests and runs
  the newest pending request first.
- Requests for the same RAW file share a decode. A pending preload can be
  promoted when it becomes the current image, the oldest speculative request
  can be superseded, and completed previews are cached by file signature.
- The LibRaw shim requests one OpenMP thread for metadata and thumbnail work,
  while preview calls receive a larger team derived from available parallelism.
- The build integrates MSVC `vcomp`, Linux `libgomp`, and a statically linked
  Homebrew `libomp` archive on macOS.
- Optional Perfetto instrumentation records request queueing, processing stages,
  queue depth, and process CPU use. A reset script makes album-thumbnail traces
  repeatable.

Temporary worker markers were also added locally inside the LibRaw submodule to
observe coarse OpenMP work such as RAF blocks and demosaic tiles. Those
submodule modifications are not included in the
[`perf/raw-preview-openmp` experimental branch](https://github.com/akelagercrantz/lap/tree/perf/raw-preview-openmp)
and are not required by the proposed shipping design.
