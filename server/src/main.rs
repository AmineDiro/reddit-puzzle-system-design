#[cfg(not(target_os = "linux"))]
compile_error!("the server needs Linux; elsewhere only the tests work: cargo test -p server --lib");

use server::canvas::Canvas;
use server::config::{Config, USAGE};
use server::const_settings::print_mem_footprint;
use server::disk::Disk;
use server::master::{MasterCore, PixelWrite};
use server::nic::Filter;
use server::spsc::SpscRingBuffer;
use server::stats::{self, WorkerStats};
use server::updates::UpdateLog;
use server::worker::WorkerCore;
use std::sync::Arc;

fn maximize_memlock() {
    unsafe {
        let rlim = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        if libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) != 0 {
            println!("Warning: Failed to set RLIMIT_MEMLOCK to infinity. AF_XDP may fail.");
        }
    }
}

fn create_certificates() -> Result<(), std::io::Error> {
    if std::path::Path::new("cert.crt").exists() && std::path::Path::new("key.key").exists() {
        return Ok(());
    }
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    std::fs::write("cert.crt", cert.cert.pem())?;
    std::fs::write("key.key", cert.key_pair.serialize_pem())?;
    Ok(())
}

fn main() {
    maximize_memlock();

    println!("Bare-metal canvas server initializing...");

    let config = Config::parse(std::env::args().skip(1)).unwrap_or_else(|e| {
        eprintln!("{e}\n\n{USAGE}");
        std::process::exit(2);
    });
    let num_workers_arg = config.workers;

    create_certificates().expect("Failed to create certificates");

    let core_ids = core_affinity::get_core_ids().expect("Failed to get core IDs");
    let num_cores = core_ids.len();

    let num_workers = num_workers_arg.unwrap_or(num_cores.saturating_sub(1));

    if num_workers == 0 {
        panic!("At least 1 worker is required. Use -w <num> to specify.");
    }

    if num_cores < 2 && num_workers_arg.is_none() {
        panic!(
            "Single core system detected. At least 2 cores are recommended, or force number of workers with -w 1"
        );
    }

    // Partition Cores
    // Core 0: Master (Primary writer + Broadcast)
    // Cores 1+: Workers (Ingress/Validation)
    let master_core_id = core_ids[0].id;

    let worker_cores: Vec<usize> = (0..num_workers)
        .map(|i| core_ids[(i + 1) % num_cores].id)
        .collect();

    println!(
        "Topology: 1 Master (Core {}), {} Workers assigned to cores {:?}",
        master_core_id,
        worker_cores.len(),
        worker_cores
    );

    let filter = Filter::load(&config.interface, num_workers as u32).unwrap_or_else(|e| {
        eprintln!("Cannot use the network card {}: {e}", config.interface);
        std::process::exit(1);
    });
    let filter = Arc::new(filter);

    print_mem_footprint(num_workers);
    let max_clients = num_workers * config.max_clients;
    println!(
        "Limits: {max_clients} clients ({} per worker), {} paints/s",
        config.max_clients,
        max_clients / config.cooldown_secs
    );

    let mut worker_queues = Vec::with_capacity(worker_cores.len());
    let mut workers = Vec::with_capacity(worker_cores.len());

    let mut worker_stats = Vec::with_capacity(worker_cores.len());

    let updates = Arc::new(UpdateLog::default());

    // Initialize Workers
    for &core_id in &worker_cores {
        let queue = Arc::new(SpscRingBuffer::<PixelWrite>::new());
        worker_queues.push(queue.clone());
        let stats = Arc::new(WorkerStats::default());
        worker_stats.push((stats.clone(), queue.clone()));
        workers.push((
            WorkerCore::new(queue, updates.clone(), &config, stats),
            core_id,
        ));
    }

    // Initialize Master
    let mut canvas = Canvas::new();
    let disk = config.canvas_file.map(|path| {
        let disk = Disk::open(&path).unwrap_or_else(|e| {
            eprintln!("Cannot use the canvas file {}: {e}", path.display());
            std::process::exit(1);
        });
        let painted = disk.pixels().iter().filter(|&&color| color != 0).count();
        println!("Canvas file {}: {painted} painted pixels", path.display());
        disk
    });
    if let Some(disk) = &disk {
        canvas.load(disk.pixels());
    }
    let mut master = MasterCore::new(worker_queues, canvas, updates, config.broadcast_interval_ms);
    master.disk = disk;

    // Spawned before the main thread is pinned, so it does not share its core.
    if let Some(dir) = config.stats_dir {
        stats::spawn_exporter(&dir, worker_stats).expect("Failed to start stats exporter");
    }

    // Spawn Workers
    let mut handles = Vec::new();
    for (i, (worker, core_id)) in workers.into_iter().enumerate() {
        let filter = filter.clone();
        let handle = std::thread::Builder::new()
            .name(format!("worker-{i}"))
            .spawn(move || worker.run(core_id, &filter, i as u32))
            .expect("Failed to spawn worker");
        handles.push(handle);
    }

    //  Run Master on main thread
    println!("Starting Master loop on core {}...", master_core_id);
    master.run(master_core_id);

    // Join threads (Master loop is infinite, so this part is technically unreachable)
    for handle in handles {
        let _ = handle.join();
    }
}
