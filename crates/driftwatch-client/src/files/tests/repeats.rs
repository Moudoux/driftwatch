//! What the kernel does after a broken connection: it sends calls again that may have run, or still run.
//!
//! Each kind of call goes through each situation twice: with stored answers, where nothing may go wrong, and without,
//! where something has to. Otherwise the test would find nothing.

use std::fs;
use std::time::Duration;

use driftwatch_nfs::nfs3_types::nfs3::*;
use tokio::time::{sleep, timeout};

use super::client::{Answer, Call, Nfs, entry, mode, size};
use super::{Files, Job, Limits, Memory, read};

/// What `Job::wait` relies on: once it returns, nothing is written any more.
#[tokio::test]
async fn a_call_outlives_its_stream_but_not_finish() {
    let mut job = Job::new().await;
    let file = job.nfs.create(&job.root, "file", 0o644).await.unwrap();
    let call = job.nfs.write_call(&file, 0, b"late");
    job.gate().hold_next("write");
    job.nfs.send(&call).await;
    job.gate().is_held().await;
    // The stream ends, as after a cut.
    job.nfs = Nfs::connect(&job.server);
    let server = job.server.clone();
    let mut finish = tokio::spawn(async move { server.finish().await });
    let early = timeout(Duration::from_millis(200), &mut finish).await;
    assert!(early.is_err(), "the write still runs");
    assert_eq!(read(&job.path("file")), "");
    job.gate().open();
    timeout(Duration::from_secs(10), finish)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read(&job.path("file")), "late");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Setattr,
    CreateUnchecked,
    CreateGuarded,
    CreateExclusive,
    Mkdir,
    Symlink,
    Remove,
    Rmdir,
    Rename,
    Write,
}

const KINDS: [Kind; 10] = [
    Kind::Setattr,
    Kind::CreateUnchecked,
    Kind::CreateGuarded,
    Kind::CreateExclusive,
    Kind::Mkdir,
    Kind::Symlink,
    Kind::Remove,
    Kind::Rmdir,
    Kind::Rename,
    Kind::Write,
];

/// A 4 KiB page: the handle, the offset and the start of the data are in the first 256 bytes of the call.
const OLD: [u8; 4096] = [b'o'; 4096];
const NEW: [u8; 4096] = [b'n'; 4096];

impl Kind {
    fn gate(self) -> &'static str {
        match self {
            Self::Setattr => "setattr",
            Self::CreateUnchecked | Self::CreateGuarded | Self::CreateExclusive => "create",
            Self::Mkdir => "mkdir",
            Self::Symlink => "symlink",
            Self::Remove => "remove",
            Self::Rmdir => "rmdir",
            Self::Rename => "rename",
            Self::Write => "write",
        }
    }

    async fn prepare(self, job: &mut Job) -> Call {
        use NFS_PROGRAM as P;
        let (nfs, root) = (&mut job.nfs, &job.root);
        let file = nfs.create(root, "file", 0o644).await.unwrap();
        nfs.write(&file, 0, b"before").await.unwrap();
        nfs.mkdir(root, "dir").await.unwrap();
        let create = |name, how| CREATE3args {
            where_: entry(root, name),
            how,
        };
        match self {
            Self::Setattr => {
                let args = SETATTR3args {
                    object: file,
                    new_attributes: size(0),
                    guard: sattrguard3::None,
                };
                nfs.nfs(P::NFSPROC3_SETATTR, &args)
            }
            Self::CreateUnchecked => {
                let args = create("file", createhow3::UNCHECKED(size(0)));
                nfs.nfs(P::NFSPROC3_CREATE, &args)
            }
            Self::CreateGuarded => {
                let args = create("new", createhow3::GUARDED(mode(0o644)));
                nfs.nfs(P::NFSPROC3_CREATE, &args)
            }
            Self::CreateExclusive => {
                let args = create("new", createhow3::EXCLUSIVE(createverf3([7; 8])));
                nfs.nfs(P::NFSPROC3_CREATE, &args)
            }
            Self::Mkdir => {
                let args = MKDIR3args {
                    where_: entry(root, "new"),
                    attributes: mode(0o755),
                };
                nfs.nfs(P::NFSPROC3_MKDIR, &args)
            }
            Self::Symlink => {
                let args = SYMLINK3args {
                    where_: entry(root, "new"),
                    symlink: symlinkdata3 {
                        symlink_attributes: sattr3::default(),
                        symlink_data: nfspath3::from(b"target".to_vec()),
                    },
                };
                nfs.nfs(P::NFSPROC3_SYMLINK, &args)
            }
            Self::Remove => {
                let args = REMOVE3args {
                    object: entry(root, "file"),
                };
                nfs.nfs(P::NFSPROC3_REMOVE, &args)
            }
            Self::Rmdir => {
                let args = RMDIR3args {
                    object: entry(root, "dir"),
                };
                nfs.nfs(P::NFSPROC3_RMDIR, &args)
            }
            Self::Rename => {
                let args = RENAME3args {
                    from: entry(root, "file"),
                    to: entry(root, "new"),
                };
                nfs.nfs(P::NFSPROC3_RENAME, &args)
            }
            Self::Write => nfs.write_call(&file, 0, &OLD),
        }
    }

    /// Whether a second run would undo what the job wrote since. The others fail instead.
    fn changes_data(self) -> bool {
        matches!(self, Self::Setattr | Self::CreateUnchecked | Self::Write)
    }

    /// Whether an answer says that it worked. All of them begin with the status.
    fn worked(answer: &Answer) -> bool {
        matches!(answer, Answer::Success(bytes) if bytes.starts_with(&[0; 4]))
    }

    /// What the job does once it has the answer.
    async fn go_on(self, job: &Job, nfs: &mut Nfs) {
        let root = &job.root;
        match self {
            Self::Setattr | Self::CreateUnchecked | Self::Write => {
                let file = nfs.lookup(root, "file").await.unwrap();
                nfs.write(&file, 0, &NEW).await.unwrap();
            }
            Self::CreateExclusive => {
                let file = nfs.lookup(root, "new").await.unwrap();
                nfs.setattr(&file, mode(0o644)).await.unwrap();
            }
            _ => {}
        }
    }

    /// As a new connection sees it.
    async fn is_right(self, job: &Job) -> bool {
        let mut nfs = Nfs::connect(&job.server);
        let names = nfs.names(&job.root, 4096).await.unwrap();
        let exists = |name: &str| names.iter().any(|other| other == name);
        match self {
            Self::Setattr | Self::CreateUnchecked | Self::Write => {
                let file = nfs.lookup(&job.root, "file").await.unwrap();
                nfs.read_at(&file, 0, 1 << 20).await.unwrap().0 == NEW[..]
            }
            Self::CreateGuarded | Self::CreateExclusive | Self::Mkdir | Self::Symlink => {
                exists("new")
            }
            Self::Remove => !exists("file"),
            Self::Rmdir => !exists("dir"),
            Self::Rename => exists("new") && !exists("file"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Situation {
    /// It ran, and its answer was lost.
    AnswerLost,
    /// It still runs when the repeat comes, and ends after it.
    StillRuns,
    /// The repeat comes first, and the call itself later, from the broken stream.
    RepeatFirst,
}

#[derive(Debug, Default, PartialEq)]
struct Problems {
    ran_twice: bool,
    false_error: bool,
    wrong_files: bool,
}

async fn try_out(kind: Kind, situation: Situation, answers: usize, memory: bool) -> Problems {
    let limits = Limits {
        answers,
        ..Limits::default()
    };
    let mut job = if memory {
        Job::with(limits, |_| vec![Files::memory(&Memory::new(1 << 20))]).await
    } else {
        Job::within(limits).await
    };
    let call = kind.prepare(&mut job).await;
    let before = job.gate().passed(kind.gate());
    let (mut broken, mut new) = (Nfs::connect(&job.server), Nfs::connect(&job.server));
    let mut problems = Problems::default();
    let (first, second) = match situation {
        Situation::AnswerLost => {
            let first = broken.run(&call).await;
            drop(broken);
            let second = new.run(&call).await;
            kind.go_on(&job, &mut new).await;
            // And once more, after the newer calls.
            let third = new.run(&call).await;
            problems.false_error |= third != first;
            (first, second)
        }
        Situation::StillRuns => {
            job.gate().hold_next(kind.gate());
            broken.send(&call).await;
            job.gate().is_held().await;
            // The stream breaks, and the call goes on.
            drop(broken);
            new.send(&call).await;
            let second = if answers > 0 {
                // It waits for the first.
                let early = timeout(Duration::from_millis(50), new.any_answer()).await;
                assert!(early.is_err(), "{kind:?}: answered before it ran");
                job.gate().open();
                let answer = new.answer(&call).await;
                kind.go_on(&job, &mut new).await;
                answer
            } else {
                // It doesn't, so the job goes on while the first copy is still there. That one runs to its end then.
                let answer = new.answer(&call).await;
                kind.go_on(&job, &mut new).await;
                job.gate().open();
                for _ in 0..500 {
                    if !kind.changes_data() || !kind.is_right(&job).await {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
                answer
            };
            (second.clone(), second)
        }
        Situation::RepeatFirst => {
            broken.send_start(&call).await;
            let second = new.run(&call).await;
            kind.go_on(&job, &mut new).await;
            broken.send_end(&call).await;
            let first = broken.answer(&call).await;
            (first, second)
        }
    };
    // The newer write goes through the same gate.
    let once = if kind == Kind::Write { 2 } else { 1 };
    problems.ran_twice = job.gate().passed(kind.gate()) - before > once;
    problems.false_error |= !Kind::worked(&first) || !Kind::worked(&second);
    problems.wrong_files = !kind.is_right(&job).await;
    problems
}

async fn all_kinds(situation: Situation) {
    for (kind, memory) in KINDS
        .iter()
        .flat_map(|kind| [(*kind, false), (*kind, true)])
    {
        let what = format!("{kind:?}, {situation:?}, in memory: {memory}");
        let problems = try_out(kind, situation, Limits::default().answers, memory).await;
        assert_eq!(problems, Problems::default(), "{what}");

        let problems = try_out(kind, situation, 0, memory).await;
        assert!(problems.ran_twice, "{what}: finds nothing");
        // What it does to the job.
        if kind.changes_data() {
            assert!(problems.wrong_files, "{what}: harmless");
        } else if !matches!(situation, Situation::StillRuns) {
            assert!(problems.false_error, "{what}: harmless");
        }
    }
}

#[tokio::test]
async fn after_the_answer_was_lost() {
    all_kinds(Situation::AnswerLost).await;
}

#[tokio::test]
async fn while_the_first_still_runs() {
    all_kinds(Situation::StillRuns).await;
}

#[tokio::test]
async fn when_the_repeat_comes_first() {
    all_kinds(Situation::RepeatFirst).await;
}

/// Many small writes to the same place over streams that break, while some are slow.
#[tokio::test]
async fn an_old_write_never_lands_over_newer_data() {
    let mut job = Job::new().await;
    let file = job.nfs.create(&job.root, "file", 0o644).await.unwrap();
    for generation in 0..200_u64 {
        let data = generation.to_le_bytes();
        let call = job.nfs.write_call(&file, 0, &data);
        let slow = generation % 4 == 0;
        if slow {
            job.gate().hold_next("write");
        }
        let mut broken = Nfs::connect(&job.server);
        broken.send(&call).await;
        if slow {
            job.gate().is_held().await;
        }
        drop(broken);
        let mut new = Nfs::connect(&job.server);
        new.send(&call).await;
        if slow {
            job.gate().open();
        }
        assert!(Kind::worked(&new.answer(&call).await));
        assert_eq!(fs::read(job.path("file")).unwrap(), data);
    }
    // A stream that broke before the server had the whole call doesn't count: the repeat ran then.
    assert_eq!(job.gate().passed("write"), 200);
}

#[tokio::test]
async fn reads_are_not_stored() {
    let mut job = Job::new().await;
    fs::write(job.path("file"), "one").unwrap();
    let file = job.nfs.lookup(&job.root, "file").await.unwrap();
    let args = READ3args {
        file: file.clone(),
        offset: 0,
        count: 10,
    };
    let call = job.nfs.nfs(NFS_PROGRAM::NFSPROC3_READ, &args);
    let first = job.nfs.run(&call).await;
    job.nfs.write(&file, 0, b"two").await.unwrap();
    assert_ne!(job.nfs.run(&call).await, first);
    assert_eq!(read(&job.path("file")), "two");
}
