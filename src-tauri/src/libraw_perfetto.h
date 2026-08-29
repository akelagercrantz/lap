#pragma once

// Local profiling bridge for LibRaw's OpenMP workers. LAP_PERFETTO is only
// defined for builds with Cargo's `perfetto` feature; normal builds compile
// every marker away before reaching the linker.
#if defined(LAP_PERFETTO) && defined(LIBRAW_USE_OPENMP)

#include <omp.h>

extern "C" int lap_perfetto_omp_work_begin(const char *name, int work_item,
                                             int omp_thread, int team_size);
extern "C" void lap_perfetto_omp_work_end();

class LapPerfettoOmpWork {
public:
  LapPerfettoOmpWork(const char *name, int work_item)
      : active_(lap_perfetto_omp_work_begin(
            name, work_item, omp_get_thread_num(), omp_get_num_threads()) != 0) {}

  ~LapPerfettoOmpWork() {
    if (active_)
      lap_perfetto_omp_work_end();
  }

  LapPerfettoOmpWork(const LapPerfettoOmpWork &) = delete;
  LapPerfettoOmpWork &operator=(const LapPerfettoOmpWork &) = delete;

private:
  bool active_;
};

#define LAP_PERFETTO_JOIN_INNER(a, b) a##b
#define LAP_PERFETTO_JOIN(a, b) LAP_PERFETTO_JOIN_INNER(a, b)
#define LAP_PERFETTO_OMP_WORK(name, work_item)                              \
  LapPerfettoOmpWork LAP_PERFETTO_JOIN(lap_perfetto_omp_work_, __LINE__)(  \
      name, work_item)

#else

#define LAP_PERFETTO_OMP_WORK(name, work_item) ((void)0)

#endif
