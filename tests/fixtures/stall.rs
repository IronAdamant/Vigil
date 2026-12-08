//! The stall shapes of `tests/fixtures/*.c`, as one std-only program for
//! systems without a C compiler at hand (Windows). `stall <shape>`.

use std::io::Write;
use std::time::{Duration, Instant};

fn spin(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut x = 0u64;
    while Instant::now() < end {
        x = x.wrapping_add(1);
        std::hint::black_box(x);
    }
}

/// Never returns, never does anything: an open handle, a worker that never
/// answers.
fn hang() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn main() {
    let shape = std::env::args().nth(1).unwrap_or_default();
    match shape.as_str() {
        // Busy: a line of output every 300 ms, forever (a migration that is working).
        "busy" => {
            for i in 1u64.. {
                println!("migrated {} rows", i * 100);
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        // CPU-bound, no output: long-running but busy, never idle.
        "spin" => loop {
            spin(1000);
        },
        // An idle server: bound and listening, no client, no output after the banner.
        "listen" => {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            println!("listening on {}", l.local_addr().unwrap());
            hang();
        }
        // A test run that passed and hangs on an open handle.
        "test" => {
            let s = ["auth", "billing", "cart", "checkout"];
            for (i, name) in s.iter().enumerate() {
                spin(300);
                println!(
                    "PASS  tests/{name}.test.ts ({}.{}s)",
                    1 + i % 3,
                    (i * 7) % 10
                );
            }
            println!("\nTest Suites: 4 passed, 4 total\nTests:       48 passed, 48 total\nTime:        6.42 s\nRan all test suites.");
            hang();
        }
        // A build that stops half way: its worker never answers.
        "build" => {
            let _ = std::fs::create_dir_all("dist");
            let m = [
                "core",
                "router",
                "store",
                "ui/button",
                "api/client",
                "charts",
            ];
            println!("vite v6.2.1 building for production...");
            for (i, name) in m.iter().enumerate() {
                spin(300);
                println!("transforming ({}) src/{name}.ts", (i + 1) * 37);
            }
            println!("518 modules transformed.");
            let _ = std::fs::write("dist/index.js", "/*bundle*/\n");
            println!("[tsc] waiting for type-check worker...");
            hang();
        }
        // A dev server that never says it is ready and never binds.
        "serve" => {
            println!("> app@0.4.2 dev\n> next dev -p 5173\n\n  Next.js 15.1.0\n  - Local: http://localhost:5173\n\n Compiling / ...");
            spin(1000);
            hang();
        }
        // A producer that exits half way, without an error and without the
        // line its waiter greps for.
        "ingest" => {
            let _ = std::fs::create_dir_all("logs");
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("logs/ingest.log")
                .unwrap();
            for b in 1..=4 {
                std::thread::sleep(Duration::from_secs(1));
                writeln!(log, "batch {b}/12 ok (500 rows)").unwrap();
            }
        }
        // Has `cmd` start a copy of itself and exits at once: a program
        // that leaves a child behind without the command saying so.
        #[cfg(windows)]
        "leave" => {
            let exe = std::env::current_exe().unwrap();
            let _ = std::process::Command::new("cmd")
                .args(["/c", "start", "", "/b"])
                .arg(exe)
                .arg("quiet")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            println!("left one behind");
        }
        // Works a fifth of the time, silently: over the CPU floor without
        // taking a core from the scenarios running beside it.
        // Ends by itself after a minute: it has no console, so nothing
        // ends it with its scenario if the scan never found it, and a
        // running copy keeps this file from being rebuilt.
        "light" => {
            let end = Instant::now() + Duration::from_secs(60);
            while Instant::now() < end {
                spin(60);
                std::thread::sleep(Duration::from_millis(240));
            }
        }
        // Waits, silent, while a copy of itself with no console (a group
        // of its own) does the work, writing to the same output.
        #[cfg(windows)]
        "proxy" => {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            let _ = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("light")
                .stdin(std::process::Stdio::null())
                .creation_flags(DETACHED_PROCESS)
                .status();
        }
        // Holds on and says so once.
        _ => {
            println!("holding on");
            hang();
        }
    }
}
