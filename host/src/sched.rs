//! Where and how urgently the host's threads run.
//!
//! The painting app comes first. Clip Studio Paint's brush engine is one
//! thread (under Wine), so the host must never crowd the core it is on:
//! - Bulk work (LZ4 compression, change detection, pan search) runs in a
//!   small pool, not one thread per core, as SCHED_BATCH at a lower nice
//!   level, so it never preempts the app on wake-up and yields to it under
//!   load. On hybrid Intel CPUs (12th gen and later) the pool sits on the
//!   E-cores, leaving every P-core to the app and the compositor.
//! - The threads that read the tablet's input and inject it are raised (via
//!   rtkit when the user may not raise priority directly), so pen and touch
//!   stay low-latency while everything else is busy.
//!
//! `encode_threads` and `encode_cpus` in host.conf (or `--encode-threads`,
//! `--encode-cpus`) override the choice.

use log::{debug, info};

/// Which CPUs the encoder pool may use.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CpuChoice {
    /// E-cores on a hybrid CPU, else any.
    #[default]
    Auto,
    All,
    List(Vec<usize>),
}

impl std::str::FromStr for CpuChoice {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim() {
            "auto" | "" => Ok(CpuChoice::Auto),
            "all" => Ok(CpuChoice::All),
            l => parse_cpu_list(l)
                .filter(|v| !v.is_empty())
                .map(CpuChoice::List)
                .ok_or_else(|| format!("expected auto, all or a CPU list like 16-23, not {l:?}")),
        }
    }
}

/// The encoder pool's size and CPUs (`None`: wherever the scheduler likes).
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub threads: usize,
    pub cpus: Option<Vec<usize>>,
}

/// Parses a kernel CPU list ("0-3,8,10-11").
pub fn parse_cpu_list(s: &str) -> Option<Vec<usize>> {
    let mut out = vec![];
    for part in s.trim().split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
                if b < a || b - a > 4096 {
                    return None;
                }
                out.extend(a..=b);
            }
            None => out.push(part.parse().ok()?),
        }
    }
    Some(out)
}

fn read_cpu_list(path: &str) -> Option<Vec<usize>> {
    parse_cpu_list(&std::fs::read_to_string(path).ok()?)
}

/// CPUs this process may run on (cgroup and taskset limits included).
pub fn allowed_cpus() -> Vec<usize> {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) == 0 {
            let v: Vec<usize> = (0..libc::CPU_SETSIZE as usize)
                .filter(|c| libc::CPU_ISSET(*c, &set))
                .collect();
            if !v.is_empty() {
                return v;
            }
        }
    }
    (0..std::thread::available_parallelism().map_or(1, |n| n.get())).collect()
}

/// E-cores of a hybrid Intel CPU, if both kinds are present.
fn efficiency_cpus() -> Option<Vec<usize>> {
    read_cpu_list("/sys/devices/cpu_core/cpus").filter(|p| !p.is_empty())?;
    read_cpu_list("/sys/devices/cpu_atom/cpus").filter(|e| !e.is_empty())
}

/// Pool size and CPUs from the user's choice, `allowed` CPUs and `ecores`.
pub fn plan_with(
    threads: Option<usize>,
    choice: &CpuChoice,
    allowed: &[usize],
    ecores: Option<Vec<usize>>,
) -> Placement {
    let only = |v: Vec<usize>| -> Option<Vec<usize>> {
        let v: Vec<usize> = v.into_iter().filter(|c| allowed.contains(c)).collect();
        (!v.is_empty()).then_some(v)
    };
    let cpus = match choice {
        CpuChoice::All => None,
        CpuChoice::List(l) => only(l.clone()),
        // Two E-cores at least, or the pool would queue up behind itself.
        CpuChoice::Auto => ecores.and_then(only).filter(|e| e.len() >= 2),
    };
    let n = cpus.as_ref().map_or(allowed.len(), Vec::len).max(1);
    // A quarter of the machine, 2 to 4 threads: a full-screen lossless
    // frame still compresses in a few ms, and most cores stay idle for
    // the app. On E-cores, up to 4 of them.
    let auto = if cpus.is_some() {
        n.min(4)
    } else {
        (n / 4).clamp(2, 4)
    };
    Placement {
        threads: threads.unwrap_or(auto).clamp(1, n.max(1)),
        cpus,
    }
}

pub fn plan(threads: Option<usize>, choice: &CpuChoice) -> Placement {
    plan_with(threads, choice, &allowed_cpus(), efficiency_cpus())
}

fn set_affinity(cpus: &[usize]) -> bool {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for c in cpus {
            libc::CPU_SET(*c, &mut set);
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
    }
}

/// Makes the calling thread a bulk-work thread: SCHED_BATCH (no wake-up
/// preemption of other tasks), nice +4, on `p.cpus`.
pub fn bulk_thread(p: &Placement) {
    unsafe {
        let param = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(0, libc::SCHED_BATCH, &param);
        // On Linux this applies to the calling thread only.
        let cur = libc::getpriority(libc::PRIO_PROCESS, 0);
        libc::setpriority(libc::PRIO_PROCESS, 0, (cur + 4).min(19));
    }
    if let Some(c) = &p.cpus {
        set_affinity(c);
    }
}

/// Sets up the global rayon pool (the encoder's workers) per `p`.
pub fn init_encoder_pool(p: Placement) {
    match &p.cpus {
        Some(c) => info!(
            "encoder: {} threads on CPUs {} (low priority)",
            p.threads,
            fmt_cpus(c)
        ),
        None => info!("encoder: {} threads (low priority)", p.threads),
    }
    let threads = p.threads;
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("inkwire-enc{i}"))
        .start_handler(move |_| bulk_thread(&p))
        .build_global();
}

fn fmt_cpus(c: &[usize]) -> String {
    let mut out: Vec<String> = vec![];
    let mut i = 0;
    while i < c.len() {
        let mut j = i;
        while j + 1 < c.len() && c[j + 1] == c[j] + 1 {
            j += 1;
        }
        out.push(if j > i {
            format!("{}-{}", c[i], c[j])
        } else {
            c[i].to_string()
        });
        i = j + 1;
    }
    out.join(",")
}

/// Nice level asked for input threads (rtkit's default floor is -15).
const INPUT_NICE: i32 = -10;

/// Raises the calling thread (one that reads and injects tablet input):
/// directly if allowed (CAP_SYS_NICE or RLIMIT_NICE), else via rtkit on
/// the system bus, from a helper thread so a slow bus can't delay input.
pub fn latency_thread(what: &'static str) {
    let tid = unsafe { libc::gettid() };
    let ok = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, INPUT_NICE) == 0 };
    if ok {
        debug!("{what}: nice {INPUT_NICE}");
        return;
    }
    let _ = std::thread::Builder::new()
        .name("inkwire-rtkit".into())
        .spawn(move || match rtkit_high_priority(tid as u64, INPUT_NICE) {
            Ok(()) => debug!("{what}: nice {INPUT_NICE} via rtkit"),
            Err(e) => debug!("{what}: normal priority ({e})"),
        });
}

fn rtkit_high_priority(tid: u64, nice: i32) -> zbus::Result<()> {
    let conn = zbus::blocking::Connection::system()?;
    conn.call_method(
        Some("org.freedesktop.RealtimeKit1"),
        "/org/freedesktop/RealtimeKit1",
        Some("org.freedesktop.RealtimeKit1"),
        "MakeThreadHighPriority",
        &(tid, nice),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_lists() {
        assert_eq!(
            parse_cpu_list("0-3,8,10-11\n"),
            Some(vec![0, 1, 2, 3, 8, 10, 11])
        );
        assert_eq!(parse_cpu_list(""), Some(vec![]));
        assert_eq!(parse_cpu_list("3-1"), None);
        assert_eq!(fmt_cpus(&[0, 1, 2, 5, 7, 8]), "0-2,5,7-8");
        assert_eq!(
            "16-19".parse::<CpuChoice>(),
            Ok(CpuChoice::List(vec![16, 17, 18, 19]))
        );
        assert!("x".parse::<CpuChoice>().is_err());
    }

    #[test]
    fn placement() {
        let all: Vec<usize> = (0..24).collect();
        // i9-12900K: P-core threads 0-15, E-cores 16-23.
        let e: Vec<usize> = (16..24).collect();
        let p = plan_with(None, &CpuChoice::Auto, &all, Some(e.clone()));
        assert_eq!(
            p,
            Placement {
                threads: 4,
                cpus: Some(e.clone())
            }
        );
        // Not hybrid: a quarter of the CPUs, 2 to 4, anywhere.
        let p = plan_with(None, &CpuChoice::Auto, &all, None);
        assert_eq!(
            p,
            Placement {
                threads: 4,
                cpus: None
            }
        );
        assert_eq!(
            plan_with(None, &CpuChoice::Auto, &[0, 1, 2, 3], None).threads,
            2
        );
        assert_eq!(plan_with(None, &CpuChoice::Auto, &[0], None).threads, 1);
        // Explicit choices; CPUs outside the allowed set are dropped.
        let p = plan_with(Some(8), &CpuChoice::All, &all, Some(e.clone()));
        assert_eq!(
            p,
            Placement {
                threads: 8,
                cpus: None
            }
        );
        let p = plan_with(None, &CpuChoice::List(vec![2, 3, 99]), &all, None);
        assert_eq!(
            p,
            Placement {
                threads: 2,
                cpus: Some(vec![2, 3])
            }
        );
        // E-cores outside a taskset: fall back to anywhere.
        let p = plan_with(None, &CpuChoice::Auto, &[0, 1, 2, 3], Some(e));
        assert_eq!(p.cpus, None);
    }
}
