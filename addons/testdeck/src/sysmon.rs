//! Real `LoadSource` on `sysinfo`: CPU rolling 10 s average and free/total RAM of the machine. The broker's tick
//! calls `refresh` once a second. Per-job figures come from the job objects (`winproc.rs`).
use crate::scheduler::Secs;
use crate::state::{Load, LoadPoint, LoadSource};
use std::collections::VecDeque;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

const CPU_WINDOW_SECS: Secs = 10.0;
const GIB: f32 = 1024.0 * 1024.0 * 1024.0;

pub struct SysMon {
    sys: System,
    cpu: VecDeque<(Secs, f32)>,
}

impl Default for SysMon {
    fn default() -> Self {
        let kind = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
            .with_memory(MemoryRefreshKind::nothing().with_ram());
        Self {
            sys: System::new_with_specifics(kind),
            cpu: VecDeque::new(),
        }
    }
}

impl LoadSource for SysMon {
    fn refresh(&mut self, now: Secs, load: &mut Load) {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        let cpu = self.sys.global_cpu_usage();
        self.cpu.push_back((now, cpu));
        while self
            .cpu
            .front()
            .is_some_and(|&(t, _)| now - t > CPU_WINDOW_SECS)
        {
            self.cpu.pop_front();
        }
        load.cpu_avg = self.cpu.iter().map(|&(_, c)| c).sum::<f32>() / self.cpu.len() as f32;
        load.ram_free_gb = self.sys.available_memory() as f32 / GIB;
        load.ram_total_gb = self.sys.total_memory() as f32 / GIB;
        load.push(LoadPoint {
            t: now,
            cpu,
            ram_free_gb: load.ram_free_gb,
        });
    }
}
