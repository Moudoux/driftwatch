//! Files with a read function of the app: one that is slow, stuck or wrong never stops anything else, and never gives wrong data.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use driftwatch_nfs::nfs3_types::nfs3::*;
use tokio::time::{sleep, timeout};

use super::client::{Answer, Call, Nfs, size};
use super::{Files, Job, Limits, Memory};

const IO: nfsstat3 = nfsstat3::NFS3ERR_IO;
const SOON: Duration = Duration::from_secs(10);

fn byte(at: u64) -> u8 {
    (at.wrapping_mul(2_654_435_761) >> 13) as u8
}

fn fill(at: u64, buf: &mut [u8]) -> usize {
    (at..).zip(&mut *buf).for_each(|(at, b)| *b = byte(at));
    buf.len()
}

/// A function that doesn't return before it is let go.
#[derive(Clone, Default)]
struct Stuck {
    state: Arc<(Mutex<bool>, Condvar)>,
    running: Arc<AtomicUsize>,
}

impl Stuck {
    fn read(&self, at: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.running.fetch_add(1, Ordering::SeqCst);
        let go = self.state.0.lock().unwrap();
        drop(self.state.1.wait_while(go, |go| !*go).unwrap());
        self.running.fetch_sub(1, Ordering::SeqCst);
        Ok(fill(at, buf))
    }

    fn file(&self, memory: &Memory, name: &str) {
        let stuck = self.clone();
        let read = move |at, buf: &mut [u8]| stuck.read(at, buf);
        memory.source(name, 100 << 20, read).unwrap();
    }

    fn let_go(&self) {
        *self.state.0.lock().unwrap() = true;
        self.state.1.notify_all();
    }

    async fn run(&self, n: usize) {
        let all = async {
            while self.running.load(Ordering::SeqCst) != n {
                sleep(Duration::from_millis(1)).await;
            }
        };
        let in_time = timeout(SOON, all).await.is_ok();
        assert!(in_time, "{} run", self.running.load(Ordering::SeqCst));
    }
}

/// Its threads would stay after a test that failed.
impl Drop for Stuck {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.let_go();
        }
    }
}

async fn job(memory: &Memory, limit: Duration) -> Job {
    let limits = Limits {
        read_function: limit,
        ..Limits::default()
    };
    Job::with(limits, |dir| vec![Files::memory(memory), Files::dir(dir)]).await
}

fn read_call(nfs: &mut Nfs, file: &nfs_fh3, offset: u64) -> Call {
    let args = READ3args {
        file: file.clone(),
        offset,
        count: 1000,
    };
    nfs.nfs(NFS_PROGRAM::NFSPROC3_READ, &args)
}

fn is_right(answer: Answer, offset: u64) -> bool {
    let Nfs3Result::Ok(read) = answer.read::<READ3res>() else {
        return false;
    };
    let mut right = vec![0; 1000];
    fill(offset, &mut right);
    *read.data == *right
}

#[tokio::test]
async fn every_place_gives_the_right_data() {
    let memory = Memory::new(1 << 20);
    const SIZE: u64 = 5_000_003;
    // Each time as much as it likes, and sometimes it is interrupted.
    let calls = AtomicUsize::new(0);
    let short = move |at, buf: &mut [u8]| {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        if n % 5 == 4 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let most = buf.len().min(1 + n * 7919 % 300_000);
        Ok(fill(at, &mut buf[..most]))
    };
    memory.source("short", SIZE, short).unwrap();
    memory
        .source("whole", SIZE, |at, buf| Ok(fill(at, buf)))
        .unwrap();
    let never = |_, _: &mut [u8]| panic!("there is nothing to read");
    memory.source("empty", 0, never).unwrap();
    let mut job = job(&memory, SOON).await;
    for name in ["short", "whole"] {
        let file = job.nfs.lookup(&job.root, name).await.unwrap();
        assert_eq!(job.nfs.getattr(&file).await.unwrap().size, SIZE);
        let mut at = 0;
        for count in [
            1,
            4096,
            1 << 20,
            65_536,
            333,
            1 << 20,
            1 << 20,
            1 << 20,
            1 << 20,
        ] {
            let (data, eof) = job.nfs.read_at(&file, at, count).await.unwrap();
            let length = (SIZE - at).min(count.into());
            let mut right = vec![0; length as usize];
            fill(at, &mut right);
            assert!(data == right && eof == (at + length == SIZE), "{at}");
            at += length;
        }
        assert_eq!(at, SIZE);
        for beyond in [SIZE, SIZE + 1, u64::MAX] {
            let (data, eof) = job.nfs.read_at(&file, beyond, 10).await.unwrap();
            assert!(data.is_empty() && eof);
        }
    }
    let empty = job.nfs.lookup(&job.root, "empty").await.unwrap();
    assert_eq!(job.nfs.read(&empty).await.unwrap(), "");
}

#[tokio::test]
async fn the_job_cant_write_to_it() {
    let memory = Memory::new(1 << 20);
    memory
        .source("file", 1000, |at, buf| Ok(fill(at, buf)))
        .unwrap();
    let mut job = job(&memory, SOON).await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let file = nfs.lookup(root, "file").await.unwrap();
    let refused = nfsstat3::NFS3ERR_ACCES;
    nfs.setattr(&file, super::client::mode(0o666))
        .await
        .unwrap();
    assert_eq!(nfs.write(&file, 0, b"x").await.unwrap_err(), refused);
    assert_eq!(nfs.setattr(&file, size(0)).await.unwrap_err(), refused);
    let how = createhow3::UNCHECKED(size(0));
    assert_eq!(
        nfs.create_how(root, "file", how).await.unwrap_err(),
        refused
    );
    let change = ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE;
    assert_eq!(nfs.access(&file).await.unwrap() & change, 0);
    let call = read_call(nfs, &file, 0);
    assert!(is_right(nfs.run(&call).await, 0));
    // Its name is the folder's, which the job may change.
    nfs.rename((root, "file"), (root, "moved")).await.unwrap();
    assert!(is_right(nfs.run(&call).await, 0));
    nfs.remove(root, "moved").await.unwrap();
    assert!(memory.list().is_empty());
}

#[tokio::test]
async fn a_wrong_function_is_an_error_and_never_data() {
    let memory = Memory::new(1 << 20);
    let fails = |at, buf: &mut [u8]| {
        fill(at, buf);
        Err(io::ErrorKind::PermissionDenied.into())
    };
    memory.source("fails", 5000, fails).unwrap();
    // Less than the file has, more than there is room for, and half of it before the error.
    memory.source("ends", 5000, |_, _| Ok(0)).unwrap();
    let too_much = |at, buf: &mut [u8]| Ok(fill(at, buf) + 1);
    memory.source("too much", 5000, too_much).unwrap();
    let half = |at, buf: &mut [u8]| match at {
        0 => Ok(fill(0, &mut buf[..500])),
        _ => Ok(0),
    };
    memory.source("half", 5000, half).unwrap();
    let panics = |_, _: &mut [u8]| panic!("as a test wants");
    memory.source("panics", 5000, panics).unwrap();
    let once = AtomicUsize::new(0);
    let sometimes = move |at, buf: &mut [u8]| match once.fetch_add(1, Ordering::SeqCst) {
        0 => Err(io::Error::other("the first time")),
        _ => Ok(fill(at, buf)),
    };
    memory.source("sometimes", 5000, sometimes).unwrap();
    let mut job = job(&memory, SOON).await;
    for name in ["fails", "ends", "too much", "half", "panics"] {
        let file = job.nfs.lookup(&job.root, name).await.unwrap();
        // More often than there are places.
        for _ in 0..40 {
            let result = job.nfs.read_at(&file, 0, 1000).await;
            assert_eq!(result.unwrap_err(), IO, "{name}");
        }
    }
    let file = job.nfs.lookup(&job.root, "sometimes").await.unwrap();
    assert_eq!(job.nfs.read_at(&file, 0, 1000).await.unwrap_err(), IO);
    let call = read_call(&mut job.nfs, &file, 0);
    assert!(is_right(job.nfs.run(&call).await, 0));
}

/// In an app with one thread, and with more blocked reads on the stream than it runs calls at once.
#[tokio::test(flavor = "current_thread")]
async fn a_slow_function_stops_nothing_else() {
    let (memory, stuck) = (Memory::new(1 << 20), Stuck::default());
    stuck.file(&memory, "slow");
    memory
        .source("fast", 5000, |at, buf| Ok(fill(at, buf)))
        .unwrap();
    memory.write("plain", b"plain").unwrap();
    let mut job = job(&memory, Duration::from_secs(600)).await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let slow = nfs.lookup(root, "slow").await.unwrap();
    let calls: Vec<_> = (0..100).map(|n| read_call(nfs, &slow, n * 1000)).collect();
    for call in &calls {
        nfs.send(call).await;
    }
    stuck.run(4).await;
    // All on the same stream.
    let others = async {
        let fast = nfs.lookup(root, "fast").await.unwrap();
        let call = read_call(nfs, &fast, 100);
        assert!(is_right(nfs.run(&call).await, 100));
        let plain = nfs.lookup(root, "plain").await.unwrap();
        nfs.write(&plain, 0, b"PL").await.unwrap();
        assert_eq!(nfs.read(&plain).await.unwrap(), "PLain");
        let disk = nfs.mount(&format!("{}/1", super::EXPORT)).await.unwrap();
        let file = nfs.create(&disk, "file", 0o644).await.unwrap();
        nfs.write(&file, 0, b"disk").await.unwrap();
        assert_eq!(nfs.read(&file).await.unwrap(), "disk");
    };
    timeout(SOON, others).await.expect("they wait for it");
    assert_eq!(stuck.running.load(Ordering::SeqCst), 4);
    stuck.let_go();
    // Each answer is the right one, in whatever order.
    let mut answers = job.nfs.answers(calls.len()).await;
    for (n, call) in (0..).zip(&calls) {
        assert!(is_right(answers.remove(&call.xid).unwrap(), n * 1000));
    }
}

/// `Job::wait` returns although a function never does, and no other call to it begins.
#[tokio::test]
async fn the_end_of_a_job_doesnt_wait_for_it() {
    let (memory, stuck) = (Memory::new(1 << 20), Stuck::default());
    stuck.file(&memory, "stuck");
    let mut job = job(&memory, Duration::from_secs(600)).await;
    let file = job.nfs.lookup(&job.root, "stuck").await.unwrap();
    for n in 0..30 {
        let call = read_call(&mut job.nfs, &file, n);
        job.nfs.send(&call).await;
    }
    stuck.run(4).await;
    // The stream breaks. The kernel asks again on the next one, which breaks too.
    for _ in 0..3 {
        job.nfs = Nfs::connect(&job.server);
        let call = read_call(&mut job.nfs, &file, 0);
        job.nfs.send(&call).await;
    }
    job.nfs = Nfs::connect(&job.server);
    timeout(SOON, job.server.finish()).await.expect("it waits");
    sleep(Duration::from_millis(100)).await;
    stuck.let_go();
    stuck.run(0).await;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(stuck.running.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_function_that_never_returns_is_an_error_in_the_end() {
    let limit = Duration::from_millis(300);
    let (memory, stuck) = (Memory::new(1 << 20), Stuck::default());
    stuck.file(&memory, "stuck");
    memory
        .source("fine", 5000, |at, buf| Ok(fill(at, buf)))
        .unwrap();
    let mut job = job(&memory, limit).await;
    let file = job.nfs.lookup(&job.root, "stuck").await.unwrap();
    let fine = job.nfs.lookup(&job.root, "fine").await.unwrap();
    // Those of a stream that broke count as well: nobody waits for their places forever.
    for n in 0..4 {
        let call = read_call(&mut job.nfs, &file, n);
        job.nfs.send(&call).await;
    }
    stuck.run(4).await;
    job.nfs = Nfs::connect(&job.server);
    let start = Instant::now();
    let result = timeout(SOON, job.nfs.read_at(&file, 0, 1000)).await;
    assert_eq!(result.expect("it waits forever").unwrap_err(), IO);
    // From now on at once, and only for this file.
    for _ in 0..20 {
        assert_eq!(job.nfs.read_at(&file, 0, 1000).await.unwrap_err(), IO);
    }
    assert!(start.elapsed() < 3 * limit, "{:?}", start.elapsed());
    let call = read_call(&mut job.nfs, &fine, 0);
    assert!(is_right(job.nfs.run(&call).await, 0));
    // It works again once they have returned.
    stuck.let_go();
    stuck.run(0).await;
    sleep(Duration::from_millis(100)).await;
    let call = read_call(&mut job.nfs, &file, 7);
    assert!(is_right(job.nfs.run(&call).await, 7));
}

/// More stuck files than a job has threads. The other kinds still work, and nothing waits forever.
#[tokio::test]
async fn many_stuck_functions_dont_stop_the_other_kinds() {
    let (memory, stuck) = (Memory::new(1 << 20), Stuck::default());
    memory.write("plain", b"plain").unwrap();
    let mut job = job(&memory, Duration::from_millis(500)).await;
    let mut calls = Vec::new();
    for n in 0..20 {
        stuck.file(&memory, &format!("{n}"));
        let file = job.nfs.lookup(&job.root, &format!("{n}")).await.unwrap();
        for at in 0..3 {
            let call = read_call(&mut job.nfs, &file, at);
            job.nfs.send(&call).await;
            calls.push(call);
        }
        // Before the next lookup, whose answer has to be the next one.
        if n == 10 {
            stuck.run(32).await;
        }
    }
    assert_eq!(stuck.running.load(Ordering::SeqCst), 32);
    let mut other = Nfs::connect(&job.server);
    let plain = other.lookup(&job.root, "plain").await.unwrap();
    assert_eq!(other.read(&plain).await.unwrap(), "plain");
    let answers = timeout(SOON, job.nfs.answers(calls.len())).await;
    for answer in answers.expect("some wait forever").into_values() {
        assert!(matches!(
            answer.read::<READ3res>(),
            Nfs3Result::Err((IO, _))
        ));
    }
    stuck.let_go();
    stuck.run(0).await;
}

/// The runtime of an app ends although a function never returns. Tokio would wait for a blocking thread of its own.
#[test]
fn a_stuck_function_doesnt_keep_the_app() {
    let (memory, stuck) = (Memory::new(1 << 20), Stuck::default());
    stuck.file(&memory, "stuck");
    let (ended, end) = std::sync::mpsc::channel();
    let app = stuck.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut job = job(&memory, Duration::from_secs(600)).await;
            let file = job.nfs.lookup(&job.root, "stuck").await.unwrap();
            let call = read_call(&mut job.nfs, &file, 0);
            job.nfs.send(&call).await;
            app.run(1).await;
        });
        drop(runtime);
        ended.send(()).unwrap();
    });
    let in_time = end.recv_timeout(SOON).is_ok();
    stuck.let_go();
    assert!(in_time, "the runtime waits for it");
}
