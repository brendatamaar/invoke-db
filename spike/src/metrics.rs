use std::collections::VecDeque;
use std::time::Instant;

const FRAME_WINDOW: usize = 300;
const FRAME_BUDGET_90HZ_MS: f64 = 1000.0 / 90.0; // 11.11 ms

#[derive(Debug, Clone, Copy, Default)]
pub struct MemorySample {
    pub working_set_mb: f64,
    pub private_mb: f64,
}

#[cfg(target_os = "windows")]
pub fn sample_process_memory() -> MemorySample {
    use std::mem::size_of;
    use windows::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            cb,
        )
    };
    if ok.as_bool() {
        MemorySample {
            working_set_mb: counters.WorkingSetSize as f64 / (1024.0 * 1024.0),
            private_mb: counters.PrivateUsage as f64 / (1024.0 * 1024.0),
        }
    } else {
        MemorySample::default()
    }
}

#[cfg(not(target_os = "windows"))]
pub fn sample_process_memory() -> MemorySample {
    MemorySample::default()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FrameStats {
    pub samples: usize,
    pub p50_paint_ms: f64,
    pub p95_paint_ms: f64,
    pub p99_paint_ms: f64,
    pub max_paint_ms: f64,
    pub dropped_90hz: usize,
    pub est_fps: f64,
}

#[derive(Debug, Clone, Default)]
pub struct QueryMetrics {
    pub ttfr_total_ms: Option<f64>,
    pub ttfr_wire_ms: Option<f64>,
    pub ttfr_decode_ms: Option<f64>,
    pub ttfr_paint_ms: Option<f64>,
    pub last_page_decode_ms: Option<f64>,
    pub last_cancel_ms: Option<f64>,
    pub tables_10k_ms: Option<f64>,
    pub tables_10k_count: Option<usize>,
}

#[derive(Debug)]
pub struct SpikeMetrics {
    pub app_start: Instant,
    pub cold_start_ms: Option<f64>,
    paint_ms_ring: VecDeque<f64>,
    frame_delta_ring: VecDeque<f64>,
    last_frame_at: Option<Instant>,
    pub query: QueryMetrics,
    pub memory: MemorySample,
    last_mem_sample: Instant,
}

impl SpikeMetrics {
    pub fn new(app_start: Instant) -> Self {
        let memory = sample_process_memory();
        Self {
            app_start,
            cold_start_ms: None,
            paint_ms_ring: VecDeque::with_capacity(FRAME_WINDOW),
            frame_delta_ring: VecDeque::with_capacity(FRAME_WINDOW),
            last_frame_at: None,
            query: QueryMetrics::default(),
            memory,
            last_mem_sample: Instant::now(),
        }
    }

    pub fn record_first_paint_if_needed(&mut self) {
        if self.cold_start_ms.is_none() {
            let ms = self.app_start.elapsed().as_secs_f64() * 1000.0;
            self.cold_start_ms = Some(ms);
            self.memory = sample_process_memory();
            println!(
                "[METRICS] Cold start -> first paint: {:.2} ms | RAM idle: WS={:.1} MB, Private={:.1} MB",
                ms, self.memory.working_set_mb, self.memory.private_mb
            );
        }
    }

    pub fn record_frame(&mut self, paint_ms: f64) {
        let now = Instant::now();
        if let Some(prev) = self.last_frame_at {
            let dt_ms = now.duration_since(prev).as_secs_f64() * 1000.0;
            // Hanya catat delta saat sedang aktif (abaikan jeda idle > 250ms agar FPS akurat saat scroll)
            if dt_ms < 250.0 {
                if self.frame_delta_ring.len() == FRAME_WINDOW {
                    self.frame_delta_ring.pop_front();
                }
                self.frame_delta_ring.push_back(dt_ms);
            }
        }
        self.last_frame_at = Some(now);

        if self.paint_ms_ring.len() == FRAME_WINDOW {
            self.paint_ms_ring.pop_front();
        }
        self.paint_ms_ring.push_back(paint_ms);

        if now.duration_since(self.last_mem_sample).as_millis() >= 500 {
            self.memory = sample_process_memory();
            self.last_mem_sample = now;
        }
    }

    pub fn refresh_memory_now(&mut self) {
        self.memory = sample_process_memory();
        self.last_mem_sample = Instant::now();
    }

    pub fn reset_frame_ring(&mut self) {
        self.paint_ms_ring.clear();
        self.frame_delta_ring.clear();
        self.last_frame_at = None;
    }

    pub fn frame_stats(&self) -> FrameStats {
        if self.paint_ms_ring.is_empty() {
            return FrameStats::default();
        }
        let mut sorted: Vec<f64> = self.paint_ms_ring.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let len = sorted.len();
        let pct = |p: f64| -> f64 {
            let idx = ((len as f64 - 1.0) * p).round() as usize;
            sorted[idx.min(len - 1)]
        };
        let dropped_90hz = sorted.iter().filter(|&&v| v > FRAME_BUDGET_90HZ_MS).count();

        let est_fps = if !self.frame_delta_ring.is_empty() {
            let avg_dt: f64 =
                self.frame_delta_ring.iter().sum::<f64>() / self.frame_delta_ring.len() as f64;
            if avg_dt > 0.0 {
                (1000.0 / avg_dt).min(240.0)
            } else {
                0.0
            }
        } else {
            0.0
        };

        FrameStats {
            samples: len,
            p50_paint_ms: pct(0.50),
            p95_paint_ms: pct(0.95),
            p99_paint_ms: pct(0.99),
            max_paint_ms: *sorted.last().unwrap_or(&0.0),
            dropped_90hz,
            est_fps,
        }
    }
}
