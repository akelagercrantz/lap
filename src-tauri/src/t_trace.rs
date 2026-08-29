//! Native Perfetto profiling support.
//!
//! Enable the `perfetto` feature to record an in-process trace. The trace is
//! written when the application exits; ordinary builds compile these helpers
//! to no-ops.

#[cfg(feature = "perfetto")]
use perfetto_sdk::{
    heap_buffer::HeapBuffer,
    pb_msg::{PbMsg, PbMsgWriter},
    producer::{Backends, Producer, ProducerInitArgsBuilder},
    protos::config::{
        data_source_config::DataSourceConfig,
        trace_config::{TraceConfig, TraceConfigBufferConfig, TraceConfigDataSource},
        track_event::track_event_config::TrackEventConfig,
    },
    tracing_session::TracingSession,
    track_event,
    track_event::{
        EventContext, TrackEvent, TrackEventCounter, TrackEventDebugArg, TrackEventFlow,
        TrackEventTrack, TrackEventType,
    },
    track_event_begin, track_event_categories, track_event_counter, track_event_end,
    track_event_instant,
};
#[cfg(feature = "perfetto")]
use std::{
    cell::Cell,
    env,
    error::Error,
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};
#[cfg(feature = "perfetto")]
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

#[cfg(feature = "perfetto")]
track_event_categories! {
    pub mod lap_categories {
        ("lap", "Lap native application work", []),
        ("raw_preview", "RAW preview scheduling and decoding", []),
        ("libraw_omp", "LibRaw OpenMP worker activity", []),
    }
}

#[cfg(feature = "perfetto")]
use lap_categories as perfetto_te_ns;

#[cfg(feature = "perfetto")]
static TRACING_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "perfetto")]
static RAW_PREVIEW_QUEUE_COUNTER: OnceLock<TrackEventTrack> = OnceLock::new();
#[cfg(feature = "perfetto")]
static PROCESS_CPU_COUNTER: OnceLock<TrackEventTrack> = OnceLock::new();

#[cfg(feature = "perfetto")]
pub struct PerfettoSession {
    session: Option<TracingSession>,
    file: Arc<Mutex<File>>,
    path: PathBuf,
    cpu_sampler: Option<JoinHandle<()>>,
}

#[cfg(feature = "perfetto")]
impl PerfettoSession {
    pub fn finish(&mut self) {
        let Some(mut session) = self.session.take() else {
            return;
        };

        TRACING_ACTIVE.store(false, Ordering::Release);
        if let Some(cpu_sampler) = self.cpu_sampler.take()
            && cpu_sampler.join().is_err()
        {
            eprintln!("Perfetto CPU sampler thread panicked");
        }
        eprintln!("Finalizing Perfetto trace at {}", self.path.display());
        session.stop_blocking();

        let file = Arc::clone(&self.file);
        session.read_trace_blocking(move |data, _end| {
            if let Ok(mut file) = file.lock() {
                if let Err(error) = file.write_all(data) {
                    eprintln!("Failed to write Perfetto trace: {error}");
                }
            }
        });
        if let Ok(mut file) = self.file.lock() {
            if let Err(error) = file.flush() {
                eprintln!("Failed to flush Perfetto trace: {error}");
            }
            if let Err(error) = file.sync_all() {
                eprintln!("Failed to sync Perfetto trace to disk: {error}");
            }
        }
        eprintln!("Perfetto trace written to {}", self.path.display());
    }
}

#[cfg(feature = "perfetto")]
impl Drop for PerfettoSession {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(not(feature = "perfetto"))]
pub struct PerfettoSession;

#[cfg(not(feature = "perfetto"))]
impl PerfettoSession {
    #[inline(always)]
    pub fn finish(&mut self) {}
}

#[cfg(feature = "perfetto")]
fn trace_config() -> Vec<u8> {
    let writer = PbMsgWriter::new();
    let heap_buffer = HeapBuffer::new(writer.stream_writer());
    let mut message = PbMsg::new(&writer).expect("failed to allocate Perfetto trace config");
    {
        let mut config = TraceConfig { msg: &mut message };
        config.set_buffers(|buffer: &mut TraceConfigBufferConfig| {
            buffer.set_size_kb(64 * 1024);
        });
        config.set_data_sources(|data_sources: &mut TraceConfigDataSource| {
            data_sources.set_config(|data_source: &mut DataSourceConfig| {
                data_source.set_name("track_event");
                data_source.set_track_event_config(|track_events: &mut TrackEventConfig| {
                    track_events.set_enabled_categories("lap");
                    track_events.set_enabled_categories("raw_preview");
                    track_events.set_enabled_categories("libraw_omp");
                });
            });
        });
    }
    message.finalize();
    let size = writer.stream_writer().get_written_size();
    let mut config = vec![0; size];
    heap_buffer.copy_into(&mut config);
    config
}

#[cfg(feature = "perfetto")]
fn try_init() -> Result<PerfettoSession, Box<dyn Error>> {
    let path = env::var_os("LAP_PERFETTO_TRACE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("lap-{}.pftrace", std::process::id())));
    let file = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?,
    ));

    Producer::init(
        ProducerInitArgsBuilder::new()
            .backends(Backends::IN_PROCESS)
            .build(),
    );
    TrackEvent::init();
    perfetto_te_ns::register()?;
    let counter = TrackEventTrack::register_counter_track(
        "RAW preview queue depth",
        TrackEventTrack::process_track_uuid(),
    )?;
    let _ = RAW_PREVIEW_QUEUE_COUNTER.set(counter);
    let counter = TrackEventTrack::register_counter_track(
        "Lap CPU (% of one logical core)",
        TrackEventTrack::process_track_uuid(),
    )?;
    let _ = PROCESS_CPU_COUNTER.set(counter);

    let mut session = TracingSession::in_process()?;
    session.setup(&trace_config());
    session.start_blocking();
    TRACING_ACTIVE.store(true, Ordering::Release);
    let cpu_sampler = match thread::Builder::new()
        .name("perfetto-cpu-sampler".into())
        .spawn(sample_process_cpu)
    {
        Ok(cpu_sampler) => cpu_sampler,
        Err(error) => {
            TRACING_ACTIVE.store(false, Ordering::Release);
            session.stop_blocking();
            return Err(error.into());
        }
    };
    eprintln!("Recording Perfetto trace to {}", path.display());

    Ok(PerfettoSession {
        session: Some(session),
        file,
        path,
        cpu_sampler: Some(cpu_sampler),
    })
}

#[cfg(feature = "perfetto")]
fn sample_process_cpu() {
    let pid = Pid::from_u32(std::process::id());
    let pids = [pid];
    let refresh_kind = ProcessRefreshKind::nothing().with_cpu();
    let mut system = System::new();

    // CPU usage is calculated from the difference between two samples. Take
    // the baseline immediately, then emit each subsequent 200 ms sample.
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), false, refresh_kind);
    while is_active() {
        thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        if !is_active() {
            break;
        }
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), false, refresh_kind);
        let Some(process) = system.process(pid) else {
            continue;
        };
        let Some(counter) = PROCESS_CPU_COUNTER.get() else {
            continue;
        };
        track_event_counter!("lap", |ctx: &mut EventContext| {
            ctx.set_track(counter);
            ctx.set_counter(TrackEventCounter::Double(process.cpu_usage() as f64));
        });
    }
}

#[cfg(feature = "perfetto")]
pub fn init() -> Option<PerfettoSession> {
    match try_init() {
        Ok(session) => Some(session),
        Err(error) => {
            eprintln!("Failed to start Perfetto tracing: {error}");
            None
        }
    }
}

#[cfg(not(feature = "perfetto"))]
#[inline(always)]
pub fn init() -> Option<PerfettoSession> {
    None
}

#[cfg(feature = "perfetto")]
#[inline]
pub(crate) fn is_active() -> bool {
    TRACING_ACTIVE.load(Ordering::Acquire)
}

/// Called directly from the locally instrumented LibRaw OpenMP work items.
/// The event stays on the calling native worker's thread track.
#[cfg(feature = "perfetto")]
#[unsafe(no_mangle)]
pub extern "C" fn lap_perfetto_omp_work_begin(
    name: *const std::os::raw::c_char,
    work_item: i32,
    omp_thread: i32,
    team_size: i32,
) -> i32 {
    if !is_active() || name.is_null() {
        return 0;
    }

    track_event!(
        "libraw_omp",
        TrackEventType::SliceBegin(name),
        |ctx: &mut EventContext| {
            ctx.add_debug_arg("omp_thread", TrackEventDebugArg::Int64(omp_thread as i64));
            ctx.add_debug_arg("team_size", TrackEventDebugArg::Int64(team_size as i64));
            if work_item >= 0 {
                ctx.add_debug_arg("work_item", TrackEventDebugArg::Int64(work_item as i64));
            }
        }
    );
    1
}

#[cfg(not(feature = "perfetto"))]
#[unsafe(no_mangle)]
pub extern "C" fn lap_perfetto_omp_work_begin(
    _: *const std::os::raw::c_char,
    _: i32,
    _: i32,
    _: i32,
) -> i32 {
    0
}

#[cfg(feature = "perfetto")]
#[unsafe(no_mangle)]
pub extern "C" fn lap_perfetto_omp_work_end() {
    if is_active() {
        track_event_end!("libraw_omp");
    }
}

#[cfg(not(feature = "perfetto"))]
#[unsafe(no_mangle)]
pub extern "C" fn lap_perfetto_omp_work_end() {}

pub(crate) struct ZoneGuard {
    #[cfg(feature = "perfetto")]
    active: bool,
    #[cfg(feature = "perfetto")]
    value: Cell<Option<u64>>,
}

impl ZoneGuard {
    #[cfg(feature = "perfetto")]
    pub(crate) fn new(active: bool) -> Self {
        Self {
            active,
            value: Cell::new(None),
        }
    }

    #[cfg(not(feature = "perfetto"))]
    #[inline(always)]
    pub(crate) fn new(_: bool) -> Self {
        Self {}
    }

    #[cfg(feature = "perfetto")]
    pub(crate) fn emit_value(&self, value: u64) {
        self.value.set(Some(value));
    }

    #[cfg(not(feature = "perfetto"))]
    #[inline(always)]
    pub(crate) fn emit_value(&self, _: u64) {}
}

#[cfg(feature = "perfetto")]
impl Drop for ZoneGuard {
    fn drop(&mut self) {
        if self.active {
            let value = self.value.get();
            track_event_end!("lap", |ctx: &mut EventContext| {
                if let Some(value) = value {
                    ctx.add_debug_arg("value", TrackEventDebugArg::Uint64(value));
                }
            });
        }
    }
}

/// Opens a Perfetto slice on the current thread and optionally adds details.
macro_rules! zone {
    ($name:literal) => {{
        #[cfg(feature = "perfetto")]
        {
            use $crate::t_trace::lap_categories as perfetto_te_ns;
            let active = $crate::t_trace::is_active();
            if active {
                perfetto_sdk::track_event_begin!("lap", $name);
            }
            $crate::t_trace::ZoneGuard::new(active)
        }
        #[cfg(not(feature = "perfetto"))]
        {
            $crate::t_trace::ZoneGuard::new(false)
        }
    }};
    ($name:literal, $($arg:tt)*) => {{
        #[cfg(feature = "perfetto")]
        {
            use $crate::t_trace::lap_categories as perfetto_te_ns;
            let active = $crate::t_trace::is_active();
            if active {
                let details = format!($($arg)*);
                perfetto_sdk::track_event_begin!(
                    "lap",
                    $name,
                    |ctx: &mut perfetto_sdk::track_event::EventContext| {
                        ctx.add_debug_arg(
                            "details",
                            perfetto_sdk::track_event::TrackEventDebugArg::String(&details),
                        );
                    }
                );
            }
            $crate::t_trace::ZoneGuard::new(active)
        }
        #[cfg(not(feature = "perfetto"))]
        {
            let _ = $name;
            let _ = format_args!($($arg)*);
            $crate::t_trace::ZoneGuard::new(false)
        }
    }};
}

pub(crate) use zone;

#[cfg(feature = "perfetto")]
pub(crate) fn raw_preview_queue_begin(request_id: u64, file_path: &str, queue_depth: usize) {
    if !is_active() {
        return;
    }
    let flow = TrackEventFlow::process_scoped_flow(request_id);
    track_event_begin!("raw_preview", "Queued", |ctx: &mut EventContext| {
        ctx.set_named_track(
            "RAW preview request",
            request_id,
            TrackEventTrack::process_track_uuid(),
        );
        ctx.set_flow(&flow);
        ctx.add_debug_arg("request_id", TrackEventDebugArg::Uint64(request_id));
        ctx.add_debug_arg("file", TrackEventDebugArg::String(file_path));
        ctx.add_debug_arg(
            "queue_depth",
            TrackEventDebugArg::Uint64(queue_depth as u64),
        );
    });
}

#[cfg(not(feature = "perfetto"))]
#[inline(always)]
pub(crate) fn raw_preview_queue_begin(_: u64, _: &str, _: usize) {}

#[cfg(feature = "perfetto")]
fn raw_preview_queue_end_impl(request_id: u64, outcome: &'static str) {
    if !is_active() {
        return;
    }
    track_event_end!("raw_preview", |ctx: &mut EventContext| {
        ctx.set_named_track(
            "RAW preview request",
            request_id,
            TrackEventTrack::process_track_uuid(),
        );
        ctx.add_debug_arg("outcome", TrackEventDebugArg::String(outcome));
    });
}

#[inline(always)]
pub(crate) fn raw_preview_queue_handoff(request_id: u64) {
    #[cfg(feature = "perfetto")]
    raw_preview_queue_end_impl(request_id, "dequeued");
    #[cfg(not(feature = "perfetto"))]
    let _ = request_id;
}

#[inline(always)]
pub(crate) fn raw_preview_queue_cancel(request_id: u64) {
    #[cfg(feature = "perfetto")]
    raw_preview_queue_end_impl(request_id, "superseded");
    #[cfg(not(feature = "perfetto"))]
    let _ = request_id;
}

#[cfg(feature = "perfetto")]
pub(crate) fn raw_preview_decode_begin(
    request_id: u64,
    file_path: &str,
    shared: bool,
    queued_us: u64,
    queue_depth: usize,
    disposition: &'static str,
) -> ZoneGuard {
    let active = is_active();
    if active {
        track_event_begin!("raw_preview", "Processing", |ctx: &mut EventContext| {
            ctx.set_named_track(
                "RAW preview request",
                request_id,
                TrackEventTrack::process_track_uuid(),
            );
            ctx.add_debug_arg("request_id", TrackEventDebugArg::Uint64(request_id));
        });

        let flow = TrackEventFlow::process_scoped_flow(request_id);
        track_event_begin!("lap", "raw_preview", |ctx: &mut EventContext| {
            ctx.set_terminating_flow(&flow);
            ctx.add_debug_arg("request_id", TrackEventDebugArg::Uint64(request_id));
            ctx.add_debug_arg("file", TrackEventDebugArg::String(file_path));
            ctx.add_debug_arg("shared", TrackEventDebugArg::Bool(shared));
            ctx.add_debug_arg("queued_us", TrackEventDebugArg::Uint64(queued_us));
            ctx.add_debug_arg(
                "queue_depth_at_enqueue",
                TrackEventDebugArg::Uint64(queue_depth as u64),
            );
            ctx.add_debug_arg("disposition", TrackEventDebugArg::String(disposition));
        });
    }
    ZoneGuard::new(active)
}

#[cfg(not(feature = "perfetto"))]
#[inline(always)]
pub(crate) fn raw_preview_decode_begin(
    _: u64,
    _: &str,
    _: bool,
    _: u64,
    _: usize,
    _: &'static str,
) -> ZoneGuard {
    ZoneGuard::new(false)
}

#[cfg(feature = "perfetto")]
pub(crate) fn raw_preview_processing_end(request_id: u64, outcome: &'static str) {
    if !is_active() {
        return;
    }
    track_event_end!("raw_preview", |ctx: &mut EventContext| {
        ctx.set_named_track(
            "RAW preview request",
            request_id,
            TrackEventTrack::process_track_uuid(),
        );
        ctx.add_debug_arg("outcome", TrackEventDebugArg::String(outcome));
    });
}

#[cfg(not(feature = "perfetto"))]
#[inline(always)]
pub(crate) fn raw_preview_processing_end(_: u64, _: &'static str) {}

#[cfg(feature = "perfetto")]
pub(crate) fn raw_preview_outcome(request_id: u64, outcome: &'static str) {
    if is_active() {
        track_event_instant!("raw_preview", "Decode outcome", |ctx: &mut EventContext| {
            ctx.add_debug_arg("request_id", TrackEventDebugArg::Uint64(request_id));
            ctx.add_debug_arg("outcome", TrackEventDebugArg::String(outcome));
        });
    }
}

#[cfg(not(feature = "perfetto"))]
#[inline(always)]
pub(crate) fn raw_preview_outcome(_: u64, _: &'static str) {}

#[cfg(feature = "perfetto")]
pub(crate) fn raw_preview_queue_depth(depth: usize) {
    if !is_active() {
        return;
    }
    if let Some(counter) = RAW_PREVIEW_QUEUE_COUNTER.get() {
        track_event_counter!("raw_preview", |ctx: &mut EventContext| {
            ctx.set_track(counter);
            ctx.set_counter(TrackEventCounter::Int64(depth as i64));
        });
    }
}

#[cfg(not(feature = "perfetto"))]
#[inline(always)]
pub(crate) fn raw_preview_queue_depth(_: usize) {}
