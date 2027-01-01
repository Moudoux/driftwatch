//! A submitter whose files aren't on its disk in plain text: `memory key=<file> on=<machine> image=<image> dir=<folder>
//! marker=<file in a tmpfs> mode=… -- <command…>`, and `scan`, which looks for that text on a whole disk.
//!
//! The job has an encrypted input at /in/secret, a file in memory at /in/small, and /out for its results, which `invert` makes.
//! They are checked, encrypted and written to `dir`. `mode`:
//! - `memory`: /out is in memory.
//! - `disk`: /out is a folder on the disk. It is the control, where `scan` has to find something.
//! - `full`: /out is in memory, and too small.
//! - `fails`: the function behind /in/secret fails in the middle of the file.
//! - `stuck`: there is /in/stuck too, whose function never returns.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use driftwatch_client::unstable::{Kind, Memory};
use driftwatch_client::{Client, Files, Network};

use crate::Args;
use crate::submit::follow;

/// Encrypted one by one, so that any place can be read.
const BLOCK: usize = 64 << 10;
const TAG: usize = 16;
const SIZE: u64 = (64 << 20) + 12_345;
const MARKER: usize = 32;
/// The marker is in each of these.
const PAGE: u64 = 4096;

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .ok()
        .context("no random numbers")?;
    Ok(bytes)
}

struct Encrypted {
    key: LessSafeKey,
    file: File,
    size: u64,
}

fn nonce(block: u64) -> Nonce {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(&block.to_be_bytes());
    Nonce::assume_unique_for_key(nonce)
}

impl Encrypted {
    /// Each with a key of its own, which only this process has.
    fn write(
        path: &Path,
        size: u64,
        mut plain: impl FnMut(u64, &mut [u8]) -> Result<()>,
    ) -> Result<Self> {
        let key = UnboundKey::new(&AES_256_GCM, &random::<32>()?)
            .ok()
            .context("no key")?;
        let key = LessSafeKey::new(key);
        let mut file = File::create(path)?;
        for block in 0..size.div_ceil(BLOCK as u64) {
            let at = block * BLOCK as u64;
            let mut data = vec![0; (size - at).min(BLOCK as u64) as usize];
            plain(at, &mut data)?;
            key.seal_in_place_append_tag(nonce(block), Aad::empty(), &mut data)
                .ok()
                .context("encrypt")?;
            file.write_all(&data)?;
        }
        file.sync_all()?;
        let file = File::open(path)?;
        Ok(Self { key, file, size })
    }

    /// As much as is in one block.
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        let (block, skip) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
        let start = block * BLOCK as u64;
        let mut data = vec![0; (self.size - start).min(BLOCK as u64) as usize + TAG];
        self.file
            .read_exact_at(&mut data, block * (BLOCK + TAG) as u64)?;
        let wrong = |_| io::Error::from(io::ErrorKind::InvalidData);
        let plain = self
            .key
            .open_in_place(nonce(block), Aad::empty(), &mut data);
        let plain = &plain.map_err(wrong)?[skip..];
        let n = plain.len().min(buf.len());
        buf[..n].copy_from_slice(&plain[..n]);
        Ok(n)
    }
}

/// The marker at the start of each page, and then the page's place.
fn plain(marker: &[u8; MARKER], at: u64, buf: &mut [u8]) {
    for (at, byte) in (at..).zip(buf) {
        let (page, place) = (at / PAGE, (at % PAGE) as usize);
        *byte = match place {
            0..MARKER => marker[place],
            _ => (page >> (place % 8 * 8)) as u8 ^ place as u8,
        };
    }
}

/// So that the marker itself is on no disk, whatever happens to this file.
fn hidden(marker: &[u8]) -> Vec<u8> {
    marker.iter().map(|b| b ^ 0x55).collect()
}

pub async fn run(args: &Args, command: Vec<String>) -> Result<()> {
    let (mode, dir) = (args.need("mode")?.to_owned(), Path::new(args.need("dir")?));
    let marker = random::<MARKER>()?;
    fs::write(args.need("marker")?, hidden(&marker))?;
    let secret = Encrypted::write(&dir.join("secret.enc"), SIZE, |at, buf| {
        plain(&marker, at, buf);
        Ok(())
    })?;

    let input = Memory::new(1 << 20);
    input.write("small", &marker)?;
    let fails = mode == "fails";
    input.source("secret", SIZE, move |at, buf| {
        if fails && at >= SIZE / 2 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        secret.read_at(buf, at)
    })?;
    if mode == "stuck" {
        input.source("stuck", SIZE, |_, _| {
            loop {
                std::thread::park();
            }
        })?;
    }
    let results = Memory::new(if mode == "full" { 16 << 20 } else { 80 << 20 });
    let out = dir.join("out");
    fs::create_dir_all(&out)?;
    let key = fs::read_to_string(args.need("key")?).context("read the key")?;
    let job = Client::new(&key)?
        .job(args.need("image")?)
        .on(args.need("on")?)
        .args(command)
        .network(Network::None)
        .timeout(Duration::from_secs(600))
        .mount("/in", Files::memory(&input).read_only())
        .mount(
            "/out",
            match mode.as_str() {
                "disk" => Files::dir(&out),
                _ => Files::memory(&results),
            },
        )
        .mount("/data", Files::dir(dir))
        .submit()
        .await?;
    follow(job).await?;

    println!("results: {} of {} bytes", results.used(), results.limit());
    for entry in results.list() {
        println!(
            "result {} {:?} {}",
            entry.path.display(),
            entry.kind,
            entry.size
        );
    }
    if mode != "memory" {
        return Ok(());
    }
    let inverted = results
        .list()
        .into_iter()
        .find(|e| e.path == Path::new("secret"));
    let inverted = inverted.context("no result")?;
    ensure!(
        inverted.size == SIZE && inverted.kind == Kind::File,
        "a wrong result"
    );
    let (mut reader, mut expected) = (results.reader("secret")?, vec![0; BLOCK]);
    Encrypted::write(&dir.join("result.enc"), SIZE, |at, buf| {
        reader.read_exact(buf)?;
        let expected = &mut expected[..buf.len()];
        plain(&marker, at, expected);
        ensure!(
            buf.iter().zip(expected).all(|(a, b)| *a == !*b),
            "wrong data near {at}"
        );
        Ok(())
    })?;
    println!("all data is right, and encrypted again");
    Ok(())
}

/// In the job: writes the opposite of a file, so that both are to be found if they get to a disk. It reads around the cache of the
/// kernel, so that each time it asks the submitter again.
pub fn invert(from: &str, to: &str, passes: u64) -> Result<()> {
    const PART: usize = 1 << 20;
    let direct = rustix::fs::OFlags::DIRECT.bits() as i32;
    let mut buffer = vec![0; PART + PAGE as usize];
    let skip = buffer.as_ptr().align_offset(PAGE as usize);
    let buffer = &mut buffer[skip..skip + PART];
    for _ in 0..passes {
        let from = fs::OpenOptions::new()
            .read(true)
            .custom_flags(direct)
            .open(from)?;
        let to = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(to)?;
        let mut at = 0;
        loop {
            let n = from.read_at(buffer, at)?;
            if n == 0 {
                break;
            }
            buffer[..n].iter_mut().for_each(|b| *b = !*b);
            to.write_all_at(&buffer[..n], at)?;
            at += n as u64;
        }
        to.sync_all()?;
    }
    println!("inverted {passes} times");
    Ok(())
}

/// Looks for the marker and its opposite on a whole disk, past the cache: `scan device=/dev/vda marker=<file>`.
pub fn scan(device: &str, marker: &str) -> Result<()> {
    const PART: usize = 4 << 20;
    let marker = hidden(&fs::read(marker)?);
    ensure!(marker.len() == MARKER, "no marker");
    let opposite: Vec<u8> = marker.iter().map(|b| !b).collect();
    let direct = rustix::fs::OFlags::DIRECT.bits() as i32;
    let size = rustix::fs::seek(File::open(device)?, rustix::fs::SeekFrom::End(0))?;
    let (next, found) = (AtomicU64::new(0), [AtomicU64::new(0), AtomicU64::new(0)]);
    let work = || -> Result<()> {
        let device = fs::OpenOptions::new()
            .read(true)
            .custom_flags(direct)
            .open(device)?;
        // Each part with the start of the next one.
        let mut buffer = vec![0; PART + 2 * PAGE as usize];
        let skip = buffer.as_ptr().align_offset(PAGE as usize);
        let buffer = &mut buffer[skip..skip + PART + PAGE as usize];
        loop {
            let at = next.fetch_add(PART as u64, Ordering::Relaxed);
            if at >= size {
                return Ok(());
            }
            let n = device.read_at(buffer, at)?;
            for (what, found) in [&marker, &opposite].into_iter().zip(&found) {
                let (mut from, end) = (0, n.min(PART));
                while let Some(next) = buffer[from..end].iter().position(|b| *b == what[0]) {
                    from += next;
                    found.fetch_add(buffer[from..n].starts_with(what).into(), Ordering::Relaxed);
                    from += 1;
                }
            }
        }
    };
    std::thread::scope(|scope| -> Result<()> {
        let all: Vec<_> = (0..6).map(|_| scope.spawn(work)).collect();
        for one in all {
            match one.join() {
                Ok(result) => result?,
                Err(_) => bail!("a thread panicked"),
            }
        }
        Ok(())
    })?;
    let [input, results] = found.map(AtomicU64::into_inner);
    println!(
        "{} GB: the input {input} times, the results {results} times",
        size >> 30
    );
    Ok(())
}
