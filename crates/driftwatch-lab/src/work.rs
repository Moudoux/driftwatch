//! What the test jobs do, and how their results are checked on the submitter's disk.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use rustix::mm::{MapFlags, ProtFlags, mmap};

fn pattern(i: usize) -> u8 {
    (i.wrapping_mul(2_654_435_761) >> 13) as u8
}

/// Writes through a shared mapping, never calls msync, and stays idle before it exits.
pub fn mmap_write(path: &str, size: usize, idle: u64) -> Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.set_len(size as u64)?;
    // SAFETY: nothing else uses the mapping.
    let map = unsafe {
        let p = mmap(
            std::ptr::null_mut(),
            size,
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::SHARED,
            &file,
            0,
        )?;
        std::slice::from_raw_parts_mut(p.cast::<u8>(), size)
    };
    drop(file);
    let half = size / 2;
    map[..half]
        .iter_mut()
        .enumerate()
        .for_each(|(i, b)| *b = pattern(i));
    println!("first half written, idle for {idle} s");
    std::thread::sleep(Duration::from_secs(idle));
    map[half..]
        .iter_mut()
        .enumerate()
        .for_each(|(i, b)| *b = pattern(half + i));
    println!("second half written, exit without msync");
    Ok(())
}

pub fn verify(path: &str, size: usize) -> Result<()> {
    let data = fs::read(path)?;
    let wrong = data
        .iter()
        .enumerate()
        .filter(|(i, b)| **b != pattern(*i))
        .count();
    println!("{path}: {} of {size} bytes, {wrong} wrong", data.len());
    if data.len() != size || wrong > 0 {
        bail!("not complete")
    }
    Ok(())
}

/// Changes names in a loop. Any error is a false one: nobody else uses the folder.
pub fn names(dir: &str, seconds: u64, worker: u32) -> Result<()> {
    let base = Path::new(dir).join(format!("w{worker}"));
    fs::create_dir(&base)?;
    let (start, mut rounds, mut errors) = (Instant::now(), 0u64, 0u64);
    let (mut last, mut slowest, mut stalls) = (Instant::now(), Duration::ZERO, 0);
    let mut check = |what: &str, r: std::io::Result<()>| {
        let took = last.elapsed();
        last = Instant::now();
        slowest = slowest.max(took);
        stalls += u32::from(took > Duration::from_secs(1));
        if let Err(e) = r {
            errors += 1;
            if errors <= 5 {
                println!("w{worker}: {what}: {e}")
            }
        }
    };
    while start.elapsed() < Duration::from_secs(seconds) {
        let p = |n: &str| base.join(format!("{n}{rounds}"));
        check("mkdir", fs::create_dir(p("d")));
        check("rename folder", fs::rename(p("d"), p("e")));
        check(
            "create",
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(p("f"))
                .and_then(|mut f| f.write_all(b"x")),
        );
        check("rename file", fs::rename(p("f"), p("e").join("g")));
        check("symlink", std::os::unix::fs::symlink("g", p("e").join("l")));
        check("read", fs::read(p("e").join("l")).map(drop));
        check("remove link", fs::remove_file(p("e").join("l")));
        check("remove file", fs::remove_file(p("e").join("g")));
        check("rmdir", fs::remove_dir(p("e")));
        rounds += 1;
    }
    let left = fs::read_dir(&base)?.count();
    println!(
        "w{worker}: {rounds} rounds, {} calls that change names, {errors} errors, {left} names left, {stalls} stalls over 1 s, slowest call {:.1} s",
        rounds * 9,
        slowest.as_secs_f64()
    );
    if errors > 0 || left > 0 {
        bail!("false errors")
    }
    fs::remove_dir(&base)?;
    Ok(())
}

fn rate(what: &str, bytes: u64, start: Instant) {
    let s = start.elapsed().as_secs_f64();
    println!(
        "{what}: {:.0} MB/s ({bytes} bytes in {s:.2} s)",
        bytes as f64 / s / 1e6
    );
}

pub const PAGE: usize = 4096;

/// A page that says where it belongs and which pass wrote it.
fn page(buf: &mut [u8], at: u64, generation: u64) {
    buf.iter_mut()
        .enumerate()
        .for_each(|(i, b)| *b = pattern(i + at as usize * 7));
    buf[..8].copy_from_slice(&at.to_le_bytes());
    buf[8..16].copy_from_slice(&generation.to_le_bytes());
}

fn block(buf: &mut [u8], mib: u64, generation: u64) {
    buf.as_chunks_mut::<PAGE>()
        .0
        .iter_mut()
        .enumerate()
        .for_each(|(i, p)| page(p, mib * 256 + i as u64, generation));
}

/// Writes the file `passes` times in place, each pass with its own generation and an fsync, so that the kernel has an
/// answer to every write of a pass before the next one starts.
pub fn big_write(path: &str, mib: u64, passes: u64) -> Result<()> {
    let mut buf = vec![0; 1 << 20];
    let start = Instant::now();
    let f = File::create(path)?;
    for generation in 1..=passes {
        for i in 0..mib {
            block(&mut buf, i, generation);
            std::os::unix::fs::FileExt::write_all_at(&f, &buf, i << 20)?;
        }
        f.sync_all()?;
    }
    rate("write", (mib * passes) << 20, start);
    Ok(())
}

/// What `big_write` wrote, checked on the submitter's disk: every page in its place, from the last pass.
pub fn verify_big(path: &str, mib: u64, passes: u64) -> Result<()> {
    let (mut f, mut got, mut want) = (File::open(path)?, vec![0; 1 << 20], vec![0; 1 << 20]);
    let (mut zero, mut old, mut other) = (0, 0, 0);
    let len = f.metadata()?.len();
    if len != mib << 20 {
        bail!("{path}: {len} bytes, not complete")
    }
    for i in 0..mib {
        f.read_exact(&mut got)?;
        block(&mut want, i, passes);
        for (g, w) in got
            .as_chunks::<PAGE>()
            .0
            .iter()
            .zip(want.as_chunks::<PAGE>().0)
        {
            if g == w {
                continue;
            }
            if g.iter().all(|b| *b == 0) {
                zero += 1
            } else if g[..8] == w[..8] && g[16..] == w[16..] {
                old += 1
            } else {
                other += 1
            }
        }
    }
    println!(
        "{path}: {mib} MiB after {passes} passes, wrong pages: {zero} empty, {old} from an older pass, {other} others"
    );
    if zero + old + other > 0 {
        bail!("wrong contents")
    }
    Ok(())
}

/// Whether the writes of `big_write` ran in the right order on the submitter's disk, and each only once. The file alone
/// shows a late write only if no later pass wrote over it. `path` is from `strace -f -xx -s 16 -e trace=pwrite64`.
pub fn write_order(path: &str) -> Result<()> {
    let number = |hex: &str| -> Option<u64> {
        let bytes: Option<Vec<u8>> = hex
            .split("\\x")
            .skip(1)
            .map(|b| u8::from_str_radix(b, 16).ok())
            .collect();
        Some(u64::from_le_bytes(bytes?.try_into().ok()?))
    };
    // `pwrite64(9, "\x00…"..., 1048576, 0`: where the data belongs and its generation are its first 16 bytes.
    let begun = |line: &str| -> Option<(u64, u64)> {
        let mut quoted = line.split_once("pwrite64(")?.1.split('"').skip(1);
        let (data, rest) = (quoted.next()?, quoted.next()?);
        let (at, generation) = data.split_at_checked(32)?;
        let offset = rest.split(", ").nth(2)?;
        let digits = offset
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(offset.len());
        let offset: u64 = offset[..digits].parse().ok()?;
        (number(at)? * PAGE as u64 == offset).then_some((offset, number(generation)?))
    };
    let (mut running, mut newest) = (HashMap::new(), HashMap::new());
    let (mut writes, mut late, mut twice) = (0, 0, 0);
    let mut seen = HashSet::new();
    for line in fs::read_to_string(path)?.lines() {
        let thread = line.split(' ').next().unwrap_or_default();
        let ended = if line.contains("pwrite64 resumed>") {
            running.remove(thread)
        } else if line.ends_with("<unfinished ...>") {
            begun(line).and_then(|w| running.insert(thread, w));
            None
        } else {
            begun(line)
        };
        let Some((offset, generation)) = ended else {
            continue;
        };
        writes += 1;
        twice += u32::from(!seen.insert((offset, generation)));
        let newest = newest.entry(offset).or_insert(generation);
        late += u32::from(generation < *newest);
        *newest = generation.max(*newest);
    }
    println!("{writes} writes on the disk, {twice} ran again, {late} landed over newer data");
    if writes == 0 {
        bail!("no writes found in {path}")
    }
    if late + twice > 0 {
        bail!("wrong order")
    }
    Ok(())
}

pub fn big_read(path: &str) -> Result<()> {
    let f = File::open(path)?;
    let mut buf = vec![0; 1 << 20];
    let (start, mut total) = (Instant::now(), 0);
    let mut f = f;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
    }
    rate("read", total, start);
    Ok(())
}

pub fn small(dir: &str, count: u32, threads: u32) -> Result<()> {
    let base = Path::new(dir).join("small");
    fs::create_dir(&base)?;
    let each = |what: &str, f: &(dyn Fn(&Path) -> std::io::Result<()> + Sync)| -> Result<()> {
        let start = Instant::now();
        std::thread::scope(|s| {
            let all: Vec<_> = (0..threads)
                .map(|t| {
                    let base = &base;
                    s.spawn(move || {
                        (t..count)
                            .step_by(threads as usize)
                            .try_for_each(|i| f(&base.join(format!("{i:05}"))))
                    })
                })
                .collect();
            all.into_iter().try_for_each(|h| h.join().unwrap())
        })?;
        let s = start.elapsed().as_secs_f64();
        println!(
            "{what} {count} files, {threads} at a time: {s:.1} s, {:.0}/s",
            f64::from(count) / s
        );
        Ok(())
    };
    each("write", &|p| fs::write(p, [7; 4096]))?;
    each("read", &|p| fs::read(p).map(drop))?;
    let start = Instant::now();
    let seen = fs::read_dir(&base)?.count();
    println!(
        "list: {seen} names in {:.2} s",
        start.elapsed().as_secs_f64()
    );
    let start = Instant::now();
    fs::remove_dir_all(&base)?;
    println!("remove all: {:.1} s", start.elapsed().as_secs_f64());
    if seen != count as usize {
        bail!("names are missing from the listing")
    }
    Ok(())
}

/// Lists a folder slowly while names in it change. Those that don't change must all be seen, each time.
pub fn listing(dir: &str, count: usize, times: u32) -> Result<()> {
    let base = Path::new(dir).join("listing");
    fs::create_dir(&base)?;
    for i in 0..count {
        File::create(base.join(format!("static-{i:05}")))?;
    }
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut seen = vec![];
    std::thread::scope(|s| -> Result<()> {
        s.spawn(|| {
            let mut i = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let p = base.join(format!("churn-{i}"));
                let _ = File::create(&p);
                let _ = fs::remove_file(&p);
                i += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        for _ in 0..times {
            let mut n = 0;
            for (i, e) in fs::read_dir(&base)?.enumerate() {
                n += usize::from(e?.file_name().as_encoded_bytes().starts_with(b"static-"));
                if i % 500 == 0 {
                    std::thread::sleep(Duration::from_millis(60))
                }
            }
            seen.push(n);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    })?;
    println!("listing: {count} names that don't change, seen: {seen:?}");
    fs::remove_dir_all(&base)?;
    if seen.iter().any(|n| *n != count) {
        bail!("a listing ended early without an error")
    }
    Ok(())
}
