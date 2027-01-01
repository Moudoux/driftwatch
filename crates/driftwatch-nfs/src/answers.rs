//! Answers of calls that change something, for when the kernel repeats them on a new connection.
//!
//! The call may have run already, or may still be running: then a second `RENAME` would fail, and a second `WRITE` could
//! land over newer data. So each call runs once, whichever copy comes first, and every copy gets the same answer.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context;
use bytes::{Buf, Bytes};
use nfs3_types::nfs3::NFS_PROGRAM;
use tokio::sync::watch;

/// The kernel only repeats calls that had no answer yet, at most 65,536 for each connection.
pub const KEPT_ANSWERS: usize = 131_072;

/// Of a WRITE only the start is hashed, as in the kernel's own server. The handle and the offset are in it.
const HASHED_OF_WRITE: usize = 256;

/// The call's id, its procedure, and a hash of its arguments with their length.
type Key = (u32, u32, u64);

pub(crate) struct Answers {
    limit: usize,
    hasher: RandomState,
    calls: Mutex<Calls>,
}

#[derive(Default)]
struct Calls {
    by_key: HashMap<Key, Call>,
    /// The finished ones, oldest first. A running call is never forgotten.
    finished: VecDeque<Key>,
}

enum Call {
    Running(watch::Receiver<Option<Bytes>>),
    Finished(Bytes),
}

/// What to do with a call.
pub(crate) enum Next {
    /// Run it. `Some` takes the answer.
    Run(Option<Running>),
    /// Another copy of it is running.
    Wait(Waiting),
    Answer(Bytes),
}

/// Whether a repeat of this procedure must not run again.
fn is_kept(procedure: u32) -> bool {
    use NFS_PROGRAM::{
        NFSPROC3_CREATE, NFSPROC3_MKDIR, NFSPROC3_REMOVE, NFSPROC3_RENAME, NFSPROC3_RMDIR,
        NFSPROC3_SETATTR, NFSPROC3_SYMLINK, NFSPROC3_WRITE,
    };
    matches!(
        NFS_PROGRAM::try_from(procedure),
        Ok(NFSPROC3_CREATE
            | NFSPROC3_MKDIR
            | NFSPROC3_SYMLINK
            | NFSPROC3_REMOVE
            | NFSPROC3_RMDIR
            | NFSPROC3_RENAME
            | NFSPROC3_SETATTR
            | NFSPROC3_WRITE)
    )
}

impl Answers {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            hasher: RandomState::new(),
            calls: Mutex::default(),
        }
    }

    /// Looks up an NFS call, and notes it as running if it is new. This has to happen in the order in which calls are
    /// received, before anything of the call runs.
    pub(crate) fn begin(self: &Arc<Self>, xid: u32, procedure: u32, args: &[u8]) -> Next {
        if self.limit == 0 || !is_kept(procedure) {
            return Next::Run(None);
        }
        let hashed = if procedure == NFS_PROGRAM::NFSPROC3_WRITE as u32 {
            &args[..args.len().min(HASHED_OF_WRITE)]
        } else {
            args
        };
        let key = (xid, procedure, self.hasher.hash_one((args.len(), hashed)));
        let mut calls = self.lock();
        match calls.by_key.get(&key) {
            Some(Call::Finished(answer)) => Next::Answer(answer.clone()),
            Some(Call::Running(answer)) => Next::Wait(Waiting(answer.clone())),
            None => {
                let (answer, waiting) = watch::channel(None);
                calls.by_key.insert(key, Call::Running(waiting));
                Next::Run(Some(Running {
                    answers: Arc::clone(self),
                    key,
                    answer,
                    finished: false,
                }))
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Calls> {
        // Nothing panics halfway through a change.
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A call that runs. Dropped without an answer (it panicked), it is forgotten, and a repeat runs.
pub(crate) struct Running {
    answers: Arc<Answers>,
    key: Key,
    answer: watch::Sender<Option<Bytes>>,
    finished: bool,
}

impl Running {
    pub(crate) fn finish(mut self, mut reply: impl Buf) -> Bytes {
        // A copy of its own: the encoder's buffer may be larger than what is in it.
        let mut answer = Vec::with_capacity(reply.remaining());
        while reply.has_remaining() {
            let chunk = reply.chunk();
            answer.extend_from_slice(chunk);
            let length = chunk.len();
            reply.advance(length);
        }
        let answer = Bytes::from(answer);
        let mut calls = self.answers.lock();
        calls
            .by_key
            .insert(self.key, Call::Finished(answer.clone()));
        calls.finished.push_back(self.key);
        if calls.finished.len() > self.answers.limit
            && let Some(oldest) = calls.finished.pop_front()
        {
            calls.by_key.remove(&oldest);
        }
        drop(calls);
        self.finished = true;
        self.answer.send_replace(Some(answer.clone()));
        answer
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.finished {
            self.answers.lock().by_key.remove(&self.key);
        }
    }
}

pub(crate) struct Waiting(watch::Receiver<Option<Bytes>>);

impl Waiting {
    pub(crate) async fn answer(mut self) -> anyhow::Result<Bytes> {
        let answer = self.0.wait_for(Option::is_some).await;
        let answer = answer.context("the first copy of a repeated call failed")?;
        Ok(answer.clone().expect("waited for an answer"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WRITE: u32 = NFS_PROGRAM::NFSPROC3_WRITE as u32;
    const RENAME: u32 = NFS_PROGRAM::NFSPROC3_RENAME as u32;
    const READ: u32 = NFS_PROGRAM::NFSPROC3_READ as u32;

    fn run(answers: &Arc<Answers>, xid: u32, procedure: u32, args: &[u8]) -> Running {
        match answers.begin(xid, procedure, args) {
            Next::Run(Some(running)) => running,
            _ => panic!("call {xid} isn't new"),
        }
    }

    fn is_answered(answers: &Arc<Answers>, xid: u32, procedure: u32, args: &[u8]) -> bool {
        matches!(answers.begin(xid, procedure, args), Next::Answer(_))
    }

    #[test]
    fn keeps_the_last_131072_answers() {
        let answers = Arc::new(Answers::new(KEPT_ANSWERS));
        assert_eq!(KEPT_ANSWERS, 131_072);
        // The first never ends while all the others do.
        let slow = run(&answers, 0, WRITE, b"slow");
        for xid in 1..=131_073 {
            run(&answers, xid, RENAME, b"a b").finish(&b"ok"[..]);
        }
        assert!(!is_answered(&answers, 1, RENAME, b"a b"));
        assert!(is_answered(&answers, 2, RENAME, b"a b"));
        assert!(is_answered(&answers, 131_073, RENAME, b"a b"));
        assert!(matches!(answers.begin(0, WRITE, b"slow"), Next::Wait(_)));
        slow.finish(&b"ok"[..]);
        assert!(is_answered(&answers, 0, WRITE, b"slow"));
        let calls = answers.lock();
        // One of them is "1", which asking for it made a running call, and it was dropped again.
        assert_eq!(calls.finished.len(), KEPT_ANSWERS);
        assert_eq!(calls.by_key.len(), KEPT_ANSWERS);
    }

    #[test]
    fn tells_calls_apart() {
        let answers = Arc::new(Answers::new(10));
        run(&answers, 7, RENAME, b"a b").finish(&b"ok"[..]);
        assert!(is_answered(&answers, 7, RENAME, b"a b"));
        for (xid, procedure, args) in [(8, RENAME, b"a b"), (7, RENAME, b"a c"), (7, WRITE, b"a b")]
        {
            drop(run(&answers, xid, procedure, args));
        }
        // Of a WRITE: the first 256 bytes, and the length.
        let mut data = vec![1; 1000];
        run(&answers, 9, WRITE, &data).finish(&b"ok"[..]);
        data[256] = 2;
        assert!(is_answered(&answers, 9, WRITE, &data));
        drop(run(&answers, 9, WRITE, &data[..999]));
        data[255] = 2;
        drop(run(&answers, 9, WRITE, &data));
    }

    #[test]
    fn reads_run_again() {
        let answers = Arc::new(Answers::new(10));
        for _ in 0..2 {
            assert!(matches!(answers.begin(1, READ, b""), Next::Run(None)));
        }
    }

    #[tokio::test]
    async fn repeats_wait_for_the_first_copy() {
        let answers = Arc::new(Answers::new(10));
        let running = run(&answers, 1, RENAME, b"");
        let Next::Wait(waiting) = answers.begin(1, RENAME, b"") else {
            panic!("doesn't wait");
        };
        running.finish(&b"done"[..]);
        assert_eq!(waiting.answer().await.unwrap(), "done");

        // One that fails to answer doesn't leave the others waiting.
        let running = run(&answers, 2, RENAME, b"");
        let Next::Wait(waiting) = answers.begin(2, RENAME, b"") else {
            panic!("doesn't wait");
        };
        drop(running);
        assert!(waiting.answer().await.is_err());
        drop(run(&answers, 2, RENAME, b""));
    }
}
