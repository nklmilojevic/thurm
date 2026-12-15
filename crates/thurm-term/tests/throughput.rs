//! Parser throughput against plain libghostty-vt, fed in PTY-sized chunks.
//!
//!   cargo test --release -p thurm-term --test throughput -- --ignored --nocapture
//!
//! `THURM_BENCH_FILE` overrides the input for `parser_throughput` and
//! `parser_throughput_full_scrollback` (default: 11 MB of generated prose).
//! The other benchmarks use fixed generated fixtures.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use thurm_proto::{PaneSize, SearchDirection};
use thurm_term::redact::Sgr8StreamFilter;
use thurm_term::terminal::{ClientView, EngineConfig, Terminal};
use thurm_term::vt::Vt;

const COLS: u16 = 79;
const ROWS: u16 = 33;

fn plain_prose_corpus() -> Vec<u8> {
    let words = [
        "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "to", "be", "or", "not",
        "that", "is", "question", "whether", "nobler", "mind", "suffer",
    ];
    let mut out = Vec::with_capacity(11_500_000);
    let mut i = 0usize;
    while out.len() < 11_000_000 {
        let len = 20 + (i * 7) % 60;
        let mut line = String::new();
        while line.len() < len {
            line.push_str(words[(i * 31 + line.len()) % words.len()]);
            line.push(' ');
        }
        out.extend_from_slice(line.trim_end().as_bytes());
        out.push(b'\n');
        i += 1;
    }
    out
}

fn corpus() -> Vec<u8> {
    if let Some(p) = std::env::var_os("THURM_BENCH_FILE") {
        return std::fs::read(p).expect("THURM_BENCH_FILE");
    }
    plain_prose_corpus()
}

fn best_of<F: FnMut()>(runs: usize, mut f: F) -> Duration {
    (0..runs)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .min()
        .unwrap()
}

fn measure_runs<F: FnMut()>(runs: usize, mut f: F) -> (Duration, Duration, Duration) {
    // One warmup run so lazy init / caches don't skew run 0.
    f();
    let mut times: Vec<Duration> = (0..runs)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .collect();
    times.sort();
    let median = times[times.len() / 2];
    (median, times[0], *times.last().unwrap())
}

#[test]
#[ignore]
fn parser_throughput_full_scrollback() {
    // Steady state: the scrollback is already full, so every new line recycles an old row.
    let data = corpus();
    let size = PaneSize {
        cols: COLS,
        rows: ROWS,
        cell_width: 8,
        cell_height: 16,
    };
    let cfg = EngineConfig {
        scrollback: 10_000,
        ..Default::default()
    };
    let mut ours = Terminal::new(size, cfg);
    ours.advance(&data);
    let thurm = best_of(5, || {
        for c in data.chunks(64 * 1024) {
            ours.advance(c);
        }
    });
    let mut t = Vt::new(COLS, ROWS, 10_000);
    t.write(&data);
    let plain = best_of(5, || {
        for c in data.chunks(64 * 1024) {
            t.write(c);
        }
    });
    println!(
        "full scrollback: libghostty-vt {:.1} ms | thurm {:.1} ms",
        plain.as_secs_f64() * 1e3,
        thurm.as_secs_f64() * 1e3
    );
}

#[test]
#[ignore]
fn parser_throughput() {
    let data = corpus();
    let mb = data.len() as f64 / 1e6;
    for chunk in [1024usize, 16 * 1024] {
        let plain = best_of(5, || {
            let mut t = Vt::new(COLS, ROWS, 10_000);
            for c in data.chunks(chunk) {
                t.write(c);
            }
        });
        let size = PaneSize {
            cols: COLS,
            rows: ROWS,
            cell_width: 8,
            cell_height: 16,
        };
        let cfg = EngineConfig {
            scrollback: 10_000,
            ..Default::default()
        };
        let ours = best_of(5, || {
            let mut t = Terminal::new(size, cfg.clone());
            for c in data.chunks(chunk) {
                t.advance(c);
            }
        });
        let fwd = best_of(5, || {
            let mut t = Terminal::new(size, cfg.clone());
            for c in data.chunks(chunk) {
                std::hint::black_box(t.advance_forward(c));
            }
        });
        let rate = |d: Duration| mb / d.as_secs_f64();
        println!(
            "{:>5} B chunks: libghostty-vt {:>6.1} ms ({:.0} MB/s) | thurm advance {:>6.1} ms ({:.0} MB/s) | advance_forward {:>6.1} ms ({:.0} MB/s)",
            chunk,
            plain.as_secs_f64() * 1e3,
            rate(plain),
            ours.as_secs_f64() * 1e3,
            rate(ours),
            fwd.as_secs_f64() * 1e3,
            rate(fwd),
        );
    }
}

#[test]
#[ignore]
fn parser_throughput_with_command_blocks() {
    let size = PaneSize {
        cols: COLS,
        rows: ROWS,
        cell_width: 8,
        cell_height: 16,
    };
    let cfg = EngineConfig {
        scrollback: 10_000,
        ..Default::default()
    };
    let mut t = Terminal::new(size, cfg);
    // Seed ~10,000 lines of scrollback interleaved with 512 completed OSC 133 command blocks
    // (18 lines per block -> ~9,700 rows in scrollback, so all 512 blocks stay alive).
    let mut seed = Vec::with_capacity(512 * 1024);
    for i in 0..512usize {
        seed.extend_from_slice(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        seed.extend_from_slice(format!("cmd-{i}\r\n\x1b]133;C\x07").as_bytes());
        for line in 0..17usize {
            seed.extend_from_slice(
                format!("block {i:03} output line {line:02} the quick brown fox jumps\r\n")
                    .as_bytes(),
            );
        }
        seed.extend_from_slice(b"\x1b]133;D;0\x07");
    }
    t.advance(&seed);
    assert_eq!(t.command_blocks().len(), 512);

    // Stream 1024 x 1 KiB chunks of single-line progress updates so all 512 blocks stay alive
    // in scrollback throughout every timed run (no blocks evicted between runs).
    let chunk: Vec<u8> = b"\rprogress update with ordinary text and numbers 1234567890123456"
        .iter()
        .copied()
        .cycle()
        .take(1024)
        .collect();

    let (med, min, max) = measure_runs(7, || {
        for _ in 0..1024 {
            t.advance(&chunk);
        }
    });
    assert_eq!(
        t.command_blocks().len(),
        512,
        "all 512 command blocks must remain alive throughout the benchmark"
    );
    println!(
        "reconcile_blocks (512 blocks, 1024x1KiB advance): median {:.3} ms (range {:.3}..{:.3} ms, 7 runs)",
        med.as_secs_f64() * 1e3,
        min.as_secs_f64() * 1e3,
        max.as_secs_f64() * 1e3,
    );
}

#[test]
#[ignore]
fn snapshot_styled_200x60() {
    let size = PaneSize {
        cols: 200,
        rows: 60,
        cell_width: 8,
        cell_height: 16,
    };
    let mut t = Terminal::new(size, EngineConfig::default());
    // Build a 200x60 full-screen styled frame (mixed bold/italic/256-color/RGB spans).
    let mut frame_a = Vec::with_capacity(32 * 1024);
    let mut frame_b = Vec::with_capacity(32 * 1024);
    for (buf, ch) in [(&mut frame_a, b'A'), (&mut frame_b, b'B')] {
        buf.extend_from_slice(b"\x1b[H");
        for r in 0..60usize {
            let fg = 31 + (r % 6);
            buf.extend_from_slice(
                format!(
                    "\x1b[1;{fg}m{:02} \x1b[38;5;{}m{:->60}\x1b[38;2;120;200;250;3m{:=>70}\x1b[0m{:-<66}",
                    r,
                    16 + (r % 200),
                    "",
                    "",
                    ch as char
                )
                .as_bytes(),
            );
            if r + 1 < 60 {
                buf.extend_from_slice(b"\r\n");
            }
        }
    }

    let mut view = ClientView::default();
    let mut toggle = false;
    let mut run_20_frames = || {
        let mut elapsed = Duration::ZERO;
        for _ in 0..20 {
            toggle = !toggle;
            t.advance(if toggle { &frame_a } else { &frame_b });
            let start = Instant::now();
            let snap = t.snapshot(1, &mut view).expect("snapshot");
            elapsed += start.elapsed();
            assert_eq!(snap.frame.lines.len(), usize::from(size.rows));
            std::hint::black_box(&snap);
        }
        elapsed
    };
    // One warmup run so lazy init / caches don't skew run 0.
    let _ = run_20_frames();
    let mut times: Vec<Duration> = (0..15).map(|_| run_20_frames()).collect();
    times.sort();
    let med = times[times.len() / 2];
    let min = times[0];
    let max = *times.last().unwrap();
    println!(
        "snapshot (200x60 styled, 20 frames): median {:.3} ms ({:.3} ms/frame, range {:.3}..{:.3} ms, 15 runs)",
        med.as_secs_f64() * 1e3,
        med.as_secs_f64() * 1e3 / 20.0,
        min.as_secs_f64() * 1e3,
        max.as_secs_f64() * 1e3,
    );
}

#[test]
#[ignore]
fn sgr8_stream_filter_throughput() {
    let plain = plain_prose_corpus();
    let mut sgr_heavy = Vec::with_capacity(11_500_000);
    let line = b"\x1b[1;32mINFO\x1b[0m \x1b[38;5;244m2026-12-15\x1b[0m \x1b[38;2;100;180;255mworker\x1b[0m processed 42 items in 1.2ms\r\n";
    while sgr_heavy.len() < 11_000_000 {
        sgr_heavy.extend_from_slice(line);
    }
    let mut sgr8_mixed = Vec::with_capacity(11_500_000);
    let secret_line = b"\x1b[1;32mAUTH\x1b[0m user=alice token=\x1b[8mSUPER_SECRET_TOKEN\x1b[28m status=ok latency=1.2ms\r\n";
    while sgr8_mixed.len() < 11_000_000 {
        sgr8_mixed.extend_from_slice(secret_line);
    }

    let mut filter = Sgr8StreamFilter::new();
    {
        filter.reset();
        let check = filter.filter_cow(&sgr8_mixed);
        assert!(matches!(check, Cow::Owned(_)));
        assert_eq!(check.len(), sgr8_mixed.len());
        assert!(!check.windows(18).any(|w| w == b"SUPER_SECRET_TOKEN"));
    }
    let (pc_med, pc_min, pc_max) = measure_runs(7, || {
        filter.reset();
        let out = filter.filter_cow(&plain);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.len(), plain.len());
        std::hint::black_box(out);
    });
    let (sc_med, sc_min, sc_max) = measure_runs(7, || {
        filter.reset();
        let out = filter.filter_cow(&sgr_heavy);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.len(), sgr_heavy.len());
        std::hint::black_box(out);
    });
    let (mc_med, mc_min, mc_max) = measure_runs(7, || {
        filter.reset();
        let out = filter.filter_cow(&sgr8_mixed);
        assert!(matches!(out, Cow::Owned(_)));
        assert_eq!(out.len(), sgr8_mixed.len());
        std::hint::black_box(out);
    });
    let (p_med, p_min, p_max) = measure_runs(7, || {
        filter.reset();
        let out = filter.filter(&plain);
        assert_eq!(out.len(), plain.len());
        std::hint::black_box(out);
    });
    let (s_med, s_min, s_max) = measure_runs(7, || {
        filter.reset();
        let out = filter.filter(&sgr_heavy);
        assert_eq!(out.len(), sgr_heavy.len());
        std::hint::black_box(out);
    });
    let plain_mb = plain.len() as f64 / 1e6;
    let sgr_mb = sgr_heavy.len() as f64 / 1e6;
    let mixed_mb = sgr8_mixed.len() as f64 / 1e6;
    println!(
        "Sgr8StreamFilter filter_cow plain ({plain_mb:.1} MB): median {:.3} ms ({:.0} MB/s, range {:.3}..{:.3} ms, 7 runs)",
        pc_med.as_secs_f64() * 1e3,
        plain_mb / pc_med.as_secs_f64(),
        pc_min.as_secs_f64() * 1e3,
        pc_max.as_secs_f64() * 1e3,
    );
    println!(
        "Sgr8StreamFilter filter_cow sgr-heavy ({sgr_mb:.1} MB): median {:.3} ms ({:.0} MB/s, range {:.3}..{:.3} ms, 7 runs)",
        sc_med.as_secs_f64() * 1e3,
        sgr_mb / sc_med.as_secs_f64(),
        sc_min.as_secs_f64() * 1e3,
        sc_max.as_secs_f64() * 1e3,
    );
    println!(
        "Sgr8StreamFilter filter_cow sgr8-concealed ({mixed_mb:.1} MB): median {:.3} ms ({:.0} MB/s, range {:.3}..{:.3} ms, 7 runs)",
        mc_med.as_secs_f64() * 1e3,
        mixed_mb / mc_med.as_secs_f64(),
        mc_min.as_secs_f64() * 1e3,
        mc_max.as_secs_f64() * 1e3,
    );
    println!(
        "Sgr8StreamFilter filter plain ({plain_mb:.1} MB): median {:.3} ms ({:.0} MB/s, range {:.3}..{:.3} ms, 7 runs)",
        p_med.as_secs_f64() * 1e3,
        plain_mb / p_med.as_secs_f64(),
        p_min.as_secs_f64() * 1e3,
        p_max.as_secs_f64() * 1e3,
    );
    println!(
        "Sgr8StreamFilter filter sgr-heavy ({sgr_mb:.1} MB): median {:.3} ms ({:.0} MB/s, range {:.3}..{:.3} ms, 7 runs)",
        s_med.as_secs_f64() * 1e3,
        sgr_mb / s_med.as_secs_f64(),
        s_min.as_secs_f64() * 1e3,
        s_max.as_secs_f64() * 1e3,
    );
}

#[test]
#[ignore]
fn scrollback_search_10k() {
    let size = PaneSize {
        cols: 120,
        rows: 40,
        cell_width: 8,
        cell_height: 16,
    };
    let cfg = EngineConfig {
        scrollback: 10_000,
        ..Default::default()
    };
    let mut t = Terminal::new(size, cfg);
    let mut buf = Vec::with_capacity(10_000 * 100);
    for i in 0..10_000usize {
        if i == 100 {
            buf.extend_from_slice(
                b"line 00100 \x1b[32mEARLY_NEEDLE_MATCH\x1b[0m padding text here\r\n",
            );
        } else if i == 5_000 {
            buf.extend_from_slice(
                b"line 05000 \x1b[8mSECRET_HIDDEN_NEEDLE\x1b[28m visible text\r\n",
            );
        } else {
            buf.extend_from_slice(
                format!(
                    "\x1b[38;5;{}mline {i:05} the quick brown fox jumps over the lazy dog 0123456789\x1b[0m\r\n",
                    16 + (i % 200)
                )
                .as_bytes(),
            );
        }
    }
    t.advance(&buf);
    // Sanity check SGR 8 blanking before timing.
    assert!(!t.search(Some("SECRET_HIDDEN_NEEDLE"), SearchDirection::Backward));
    assert!(t.search(Some("EARLY_NEEDLE_MATCH"), SearchDirection::Backward));

    let (med, min, max) = measure_runs(7, || {
        t.search(None, SearchDirection::Backward);
        assert!(t.search(Some("EARLY_NEEDLE_MATCH"), SearchDirection::Backward));
        t.search(None, SearchDirection::Forward);
        assert!(t.search(Some("EARLY_NEEDLE_MATCH"), SearchDirection::Forward));
    });
    println!(
        "search (10k scrollback, Backward+Forward): median {:.3} ms (range {:.3}..{:.3} ms, 7 runs)",
        med.as_secs_f64() * 1e3,
        min.as_secs_f64() * 1e3,
        max.as_secs_f64() * 1e3,
    );
}
