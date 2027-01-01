//! Folders in memory: that they work as those on a disk, their limit, and one job with all kinds.

use std::fs;

use driftwatch_nfs::nfs3_types::nfs3::*;

use super::client::{Nfs, mode, size};
use super::{EXPORT, Files, Job, Limits, Memory, OpenFiles, SHIFT, Worker, my_gid, my_uid};
use crate::unstable::Kind;

const ENTRY: u64 = super::super::memory::ENTRY;
const FULL: nfsstat3 = nfsstat3::NFS3ERR_NOSPC;

async fn job(memory: &Memory) -> Job {
    Job::with(Limits::default(), |_| vec![Files::memory(memory)]).await
}

fn names(memory: &Memory) -> Vec<String> {
    let list = memory.list().into_iter();
    list.map(|entry| entry.path.to_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn files_are_live_both_ways() {
    let memory = Memory::new(8 << 20);
    memory.write("dir/given", b"from the app").unwrap();
    let mut job = job(&memory).await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let dir = nfs.lookup(root, "dir").await.unwrap();
    let given = nfs.lookup(&dir, "given").await.unwrap();
    assert_eq!(nfs.read(&given).await.unwrap(), "from the app");
    let file = nfs.create(&dir, "file", 0o640).await.unwrap();
    nfs.write(&file, 0, b"from the job").await.unwrap();
    assert_eq!(memory.read("dir/file").unwrap(), b"from the job");

    let data: Vec<u8> = (0..1 << 20).map(|i: u32| (i / 7) as u8).collect();
    nfs.write(&file, 5, &data).await.unwrap();
    let (part, eof) = nfs.read_at(&file, 5, 1 << 20).await.unwrap();
    assert!(part == data && eof);
    let (part, eof) = nfs.read_at(&file, 0, 1 << 20).await.unwrap();
    assert!(part.len() == 1 << 20 && !eof);
    let (part, eof) = nfs.read_at(&file, u64::MAX - 5, 100).await.unwrap();
    assert!(part.is_empty() && eof);

    let seen = nfs.getattr(&file).await.unwrap();
    let (uid, gid) = (SHIFT + my_uid(), SHIFT + my_gid());
    assert_eq!((seen.uid, seen.gid, seen.mode), (uid, gid, 0o640));
    assert_eq!((seen.size, seen.type_), (5 + (1 << 20), ftype3::NF3REG));

    // What the app removes is gone for the job.
    memory.remove("dir").unwrap();
    let stale = nfsstat3::NFS3ERR_STALE;
    assert_eq!(nfs.read(&file).await.unwrap_err(), stale);
    assert_eq!(nfs.write(&file, 0, b"x").await.unwrap_err(), stale);
    assert_eq!(nfs.names(&dir, 4096).await.unwrap_err(), stale);
    assert_eq!(memory.used(), 0);
}

#[tokio::test]
async fn names_and_attributes_work_as_on_a_disk() {
    let memory = Memory::new(1 << 20);
    for memory in [None, Some(&memory)] {
        // The disk is the control: what is expected here is what it does.
        let mut job = match memory {
            Some(memory) => job(memory).await,
            None => Job::new().await,
        };
        let (nfs, root) = (&mut job.nfs, &job.root);
        let file = nfs.create(root, "file", 0o600).await.unwrap();
        nfs.write(&file, 0, b"data").await.unwrap();
        let exists = nfsstat3::NFS3ERR_EXIST;
        let again = nfs.create(root, "file", 0o600).await;
        assert_eq!(again.unwrap_err(), exists);
        let how = createhow3::UNCHECKED(mode(0o777));
        let same = nfs.create_how(root, "file", how).await.unwrap();
        assert_eq!(same.data, file.data);
        assert_eq!(nfs.getattr(&file).await.unwrap().mode, 0o600);
        let how = createhow3::UNCHECKED(size(2));
        nfs.create_how(root, "file", how).await.unwrap();
        assert_eq!(nfs.read(&file).await.unwrap(), "da");
        nfs.setattr(&file, size(4)).await.unwrap();
        assert_eq!(nfs.read(&file).await.unwrap(), "da\0\0");

        let how = |n| createhow3::EXCLUSIVE(createverf3([n; 8]));
        let excl = nfs.create_how(root, "excl", how(1)).await.unwrap();
        let same = nfs.create_how(root, "excl", how(1)).await.unwrap();
        assert_eq!(same.data, excl.data);
        let other = nfs.create_how(root, "excl", how(2)).await;
        assert_eq!(other.unwrap_err(), exists);
        let time = nfstime3 {
            seconds: 2000,
            nseconds: 5,
        };
        let times = sattr3 {
            mtime: set_mtime::SET_TO_CLIENT_TIME(time),
            ..sattr3::default()
        };
        nfs.setattr(&excl, times).await.unwrap();
        assert_eq!(nfs.getattr(&excl).await.unwrap().mtime, time);
        let to_root = sattr3 {
            uid: set_uid3::Some(0),
            ..sattr3::default()
        };
        let refused = nfs.setattr(&excl, to_root).await.unwrap_err();
        assert_eq!(refused, nfsstat3::NFS3ERR_PERM);

        let dir = nfs.mkdir(root, "dir").await.unwrap();
        let inner = nfs.mkdir(&dir, "inner").await.unwrap();
        assert_eq!(nfs.lookup(&inner, "..").await.unwrap().data, dir.data);
        assert_eq!(nfs.lookup(root, "..").await.unwrap().data, root.data);
        assert!(nfs.remove(root, "dir").await.is_err());
        assert!(nfs.rmdir(root, "file").await.is_err());
        let full = nfs.rmdir(root, "dir").await.unwrap_err();
        assert_eq!(full, nfsstat3::NFS3ERR_NOTEMPTY);
        for bad in ["", "a/b", "nul\0"] {
            assert!(nfs.create(root, bad, 0o600).await.is_err(), "{bad:?}");
        }
        let long = "x".repeat(256);
        let long = nfs.create(root, &long, 0o600).await.unwrap_err();
        assert_eq!(long, nfsstat3::NFS3ERR_NAMETOOLONG);

        // Renames: into itself, over something else, over an empty and a full folder.
        let inside = nfs.rename((root, "dir"), (&inner, "x")).await;
        assert_eq!(inside.unwrap_err(), nfsstat3::NFS3ERR_INVAL);
        assert!(nfs.rename((root, "file"), (root, "dir")).await.is_err());
        assert!(nfs.rename((root, "dir"), (root, "file")).await.is_err());
        nfs.rename((root, "file"), (root, "file")).await.unwrap();
        nfs.rename((root, "file"), (&inner, "moved")).await.unwrap();
        assert_eq!(nfs.read(&file).await.unwrap(), "da\0\0");
        nfs.rename((root, "excl"), (&inner, "moved")).await.unwrap();
        assert!(nfs.read(&file).await.is_err(), "it was replaced");
        nfs.mkdir(root, "empty").await.unwrap();
        let over_full = nfs.rename((root, "empty"), (root, "dir")).await;
        assert_eq!(over_full.unwrap_err(), nfsstat3::NFS3ERR_NOTEMPTY);
        nfs.rename((root, "dir"), (root, "empty")).await.unwrap();
        assert_eq!(nfs.getattr(root).await.unwrap().nlink, 3);

        let link = nfs.symlink(root, "link", "../out/secret").await.unwrap();
        assert_eq!(nfs.readlink(&link).await.unwrap(), "../out/secret");
        assert!(nfs.read(&link).await.is_err());
        let fifo = nfs.mkfifo(root, "fifo").await.unwrap_err();
        assert_eq!(fifo, nfsstat3::NFS3ERR_PERM);
        let mut left = nfs.names(root, 4096).await.unwrap();
        left.sort();
        assert_eq!(left, [".", "..", "empty", "link"]);

        // The mode counts for the one user that there is.
        let all = ACCESS3_READ | ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_EXECUTE;
        for (bits, granted) in [
            (0o644, ACCESS3_READ | ACCESS3_MODIFY | ACCESS3_EXTEND),
            (0o444, ACCESS3_READ),
            (0o077, 0),
        ] {
            if super::is_root() {
                break;
            }
            let file = nfs.create(root, "mode", bits).await.unwrap();
            assert_eq!(nfs.access(&file).await.unwrap() & all, granted, "{bits:o}");
            nfs.remove(root, "mode").await.unwrap();
        }
    }
    assert_eq!(memory.list()[3].kind, Kind::Link);
    let through = memory.read("link/x").unwrap_err();
    assert_eq!(through.kind(), std::io::ErrorKind::NotADirectory);
}

#[tokio::test]
async fn lists_large_folders_while_they_change() {
    let memory = Memory::new(16 << 20);
    let mut expected: Vec<String> = (0..2000).map(|i| format!("file-{i:04}")).collect();
    for name in &expected {
        memory.write(name, name.as_bytes()).unwrap();
    }
    let mut job = job(&memory).await;
    expected.splice(0..0, [".".to_owned(), "..".to_owned()]);
    for count in [1024, 32 << 10, 1 << 20] {
        assert!(job.nfs.names(&job.root, count).await.unwrap() == expected);
        let entries = job.nfs.list(&job.root, count).await.unwrap();
        assert_eq!(entries.len(), 2002);
        for entry in entries.into_iter().skip(2).step_by(500) {
            let name = String::from_utf8(entry.name.0.to_vec()).unwrap();
            let file = entry.name_handle.unwrap();
            assert_eq!(job.nfs.read(&file).await.unwrap(), name);
            assert_eq!(entry.name_attributes.unwrap().fileid, entry.fileid);
        }
    }
    // A list that goes on after what it has shown was deleted misses nothing.
    let mut nfs = Nfs::connect(&job.server);
    let (mut seen, mut args) = (Vec::new(), (0, cookieverf3::default()));
    loop {
        let call = READDIR3args {
            dir: job.root.clone(),
            cookie: args.0,
            cookieverf: args.1,
            count: 1024,
        };
        let call = nfs.nfs(NFS_PROGRAM::NFSPROC3_READDIR, &call);
        let Nfs3Result::Ok(part) = nfs.run(&call).await.read::<READDIR3res>() else {
            panic!("no list");
        };
        for entry in part.reply.entries.into_inner() {
            args.0 = entry.cookie;
            let name = String::from_utf8(entry.name.0.to_vec()).unwrap();
            if name.starts_with("file") {
                memory.remove(&name).unwrap();
            }
            seen.push(name);
        }
        if part.reply.eof {
            break;
        }
        args.1 = part.cookieverf;
    }
    assert!(seen == expected);
    assert_eq!(memory.used(), 0);
}

#[tokio::test]
async fn nothing_gets_around_the_limit() {
    const LIMIT: u64 = 64 << 10;
    let memory = Memory::new(LIMIT);
    let mut job = job(&memory).await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let stat = nfs.fsstat(root).await.unwrap();
    assert_eq!((stat.tbytes, stat.abytes), (LIMIT, LIMIT));
    let file = nfs.create(root, "file", 0o644).await.unwrap();
    let room = (LIMIT - ENTRY) / 4096 * 4096;

    // A write is there as a whole or not at all.
    nfs.write(&file, 0, b"before").await.unwrap();
    let much = vec![1; room as usize + 1];
    assert_eq!(nfs.write(&file, 0, &much).await.unwrap_err(), FULL);
    assert_eq!(nfs.read(&file).await.unwrap(), "before");
    // Holes, by a size and by a write far away.
    for far in [room + 1, 1 << 40, i64::MAX as u64] {
        assert_eq!(nfs.setattr(&file, size(far)).await.unwrap_err(), FULL);
        assert_eq!(nfs.write(&file, far - 1, b"x").await.unwrap_err(), FULL);
    }
    for beyond in [i64::MAX as u64, u64::MAX] {
        assert!(nfs.write(&file, beyond, b"x").await.is_err());
    }
    assert!(nfs.setattr(&file, size(u64::MAX)).await.is_err());
    let how = createhow3::GUARDED(size(1 << 30));
    let hole = nfs.create_how(root, "hole", how).await;
    assert_eq!(hole.unwrap_err(), FULL);
    assert_eq!(names(&memory), ["file"]);
    nfs.setattr(&file, size(room)).await.unwrap();
    assert_eq!(nfs.read(&file).await.unwrap().len() as u64, room);
    nfs.setattr(&file, size(0)).await.unwrap();

    // Empty files, folders and links, and then long names for them.
    let mut made = 1;
    loop {
        let name = format!("{made}");
        let result = match made % 3 {
            0 => nfs.create(root, &name, 0o644).await,
            1 => nfs.mkdir(root, &name).await,
            _ => nfs.create(root, &name, 0o400).await,
        };
        match result {
            Ok(_) => made += 1,
            Err(err) => break assert_eq!(err, FULL),
        }
    }
    assert_eq!(made, LIMIT / ENTRY);
    assert_eq!(memory.used(), LIMIT);
    let link = nfs.symlink(root, "link", "x").await;
    assert_eq!(link.unwrap_err(), FULL);
    let how = createhow3::EXCLUSIVE(createverf3([1; 8]));
    assert_eq!(nfs.create_how(root, "x", how).await.unwrap_err(), FULL);
    assert_eq!(nfs.fsstat(root).await.unwrap().abytes, 0);

    // A file that is deleted while it is open gets another name, also now, and counts until it is closed.
    nfs.rename((root, "2"), (root, ".nfs0001")).await.unwrap();
    assert_eq!(memory.used(), LIMIT);
    nfs.remove(root, ".nfs0001").await.unwrap();
    nfs.create(root, "room again", 0o644).await.unwrap();

    // A link's target.
    memory.clear();
    let target = "x".repeat(4000);
    let mut links = 0;
    while nfs
        .symlink(root, &format!("{links}"), &target)
        .await
        .is_ok()
    {
        links += 1;
    }
    assert_eq!(links, LIMIT / (ENTRY + 4096));
}

#[tokio::test]
async fn nfs_files_arent_left_among_the_results() {
    let memory = Memory::new(1 << 20);
    memory.write(".nfs0001", b"the app's own").unwrap();
    for name in ["left", "closed", "kept", "dir/moved"] {
        memory.write(name, name.as_bytes()).unwrap();
    }
    let mut job = job(&memory).await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let left = nfs.lookup(root, "left").await.unwrap();
    let dir = nfs.lookup(root, "dir").await.unwrap();
    for (from, to) in [
        ((root, "left"), (root, ".nfs0002")),
        ((root, "closed"), (root, ".nfs0003")),
        // Renamed again, and in a folder that is renamed itself.
        ((root, "kept"), (root, ".nfs0004")),
        ((root, ".nfs0004"), (root, "kept")),
        ((&dir, "moved"), (&dir, ".nfs0005")),
        ((root, "dir"), (root, "other")),
    ] {
        nfs.rename(from, to).await.unwrap();
    }
    nfs.write(&left, 0, b"still").await.unwrap();
    nfs.remove(root, ".nfs0003").await.unwrap();
    job.server.clean_up().await.unwrap();
    assert_eq!(names(&memory), [".nfs0001", "kept", "other"]);
}

/// A folder on a disk, results in memory, and encrypted data, which the job copies from one to the other.
#[tokio::test]
async fn one_job_has_all_kinds() {
    let (input, results) = (Memory::new(1 << 20), Memory::new(4 << 20));
    input.write("plain", b"plain").unwrap();
    let encrypted: Vec<u8> = (0..3 << 20).map(|i: u32| (i / 3) as u8 ^ 0x5a).collect();
    let length = encrypted.len() as u64;
    input
        .source("secret", length, move |at, buf| {
            let from = &encrypted[at as usize..][..buf.len()];
            buf.iter_mut()
                .zip(from)
                .for_each(|(to, from)| *to = from ^ 0x5a);
            Ok(buf.len())
        })
        .unwrap();
    let mut job = Job::with(Limits::default(), |dir| {
        vec![
            Files::dir(dir),
            Files::memory(&input).read_only(),
            Files::memory(&results),
            // The same one again, and here it can change.
            Files::memory(&input),
        ]
    })
    .await;
    let mut roots = Vec::new();
    for n in 0..4 {
        roots.push(job.nfs.mount(&format!("{EXPORT}/{n}")).await.unwrap());
    }
    assert!(job.nfs.mount(&format!("{EXPORT}/4")).await.is_err());
    let nfs = &mut job.nfs;
    let secret = nfs.lookup(&roots[1], "secret").await.unwrap();
    let (on_disk, result) = (
        nfs.create(&roots[0], "copy", 0o644).await.unwrap(),
        nfs.create(&roots[2], "copy", 0o644).await.unwrap(),
    );
    for at in (0..length).step_by(700_000) {
        let (data, eof) = nfs.read_at(&secret, at, 700_000).await.unwrap();
        assert_eq!(eof, at + 700_000 >= length);
        nfs.write(&on_disk, at, &data).await.unwrap();
        nfs.write(&result, at, &data).await.unwrap();
    }
    let right: Vec<u8> = (0..3 << 20).map(|i: u32| (i / 3) as u8).collect();
    assert!(results.read("copy").unwrap() == right);
    assert!(fs::read(job.temp.0.join("in/copy")).unwrap() == right);

    // Otherwise the kernel takes them for the same file system.
    let mut systems = Vec::new();
    for root in &roots {
        systems.push(nfs.getattr(root).await.unwrap().fsid);
    }
    systems.sort_unstable();
    systems.dedup();
    assert_eq!(systems.len(), 4);
    // Nothing is renamed from one to another.
    for (from, to) in [(0, 2), (2, 0), (2, 3)] {
        let moved = nfs.rename((&roots[from], "copy"), (&roots[to], "moved"));
        assert_eq!(moved.await.unwrap_err(), nfsstat3::NFS3ERR_XDEV);
    }
    // Only the way in makes one read-only.
    let plain = nfs.lookup(&roots[1], "plain").await.unwrap();
    let (root, refused) = (&roots[1], nfsstat3::NFS3ERR_ROFS);
    for result in [
        nfs.write(&plain, 0, b"x").await,
        nfs.setattr(&plain, size(0)).await,
        nfs.setattr(&secret, mode(0o600)).await,
        nfs.create(root, "new", 0o644).await.map(drop),
        nfs.mkdir(root, "new").await.map(drop),
        nfs.symlink(root, "new", "x").await.map(drop),
        nfs.remove(root, "plain").await,
        nfs.rename((root, "plain"), (root, "new")).await,
    ] {
        assert_eq!(result.unwrap_err(), refused);
    }
    let change = ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE;
    assert_eq!(nfs.access(&plain).await.unwrap() & change, 0);
    let plain = nfs.lookup(&roots[3], "plain").await.unwrap();
    nfs.write(&plain, 0, b"PL").await.unwrap();
    assert_eq!(input.read("plain").unwrap(), b"PLain");
    job.server.sync().await.unwrap();
    job.server.clean_up().await.unwrap();
    assert!(fs::read(job.path("copy")).unwrap() == right);
}

#[tokio::test]
async fn belongs_to_the_images_user_too() {
    let memory = Memory::new(1 << 20);
    memory.write("file", b"data").unwrap();
    let job = Job::start(Limits::default(), |_| vec![Files::memory(&memory)], true).await;
    let mut nfs = Nfs::connect(&job.server);
    for uid in [0, SHIFT] {
        nfs.uid = Some(uid);
        assert_eq!(nfs.getattr(&job.root).await.unwrap().uid, SHIFT);
    }
    nfs.uid = Some(SHIFT + 1234);
    let file = nfs.lookup(&job.root, "file").await.unwrap();
    assert_eq!(nfs.getattr(&file).await.unwrap().uid, SHIFT + 1234);
    nfs.write(&file, 0, b"D").await.unwrap();
    nfs.uid = Some(SHIFT + 1235);
    assert!(!nfs.is_served().await);
}

/// The results of one job are the input of the next, which doesn't know the handles of the first.
#[tokio::test]
async fn two_jobs_can_have_the_same_folder() {
    let memory = Memory::new(1 << 20);
    let mut first = job(&memory).await;
    let file = first.nfs.create(&first.root, "a", 0o644).await.unwrap();
    first.nfs.write(&file, 0, b"one").await.unwrap();
    first
        .nfs
        .rename((&first.root, "a"), (&first.root, ".nfs1"))
        .await
        .unwrap();
    let mut second = job(&memory).await;
    let file = second.nfs.lookup(&second.root, ".nfs1").await.unwrap();
    assert_eq!(second.nfs.read(&file).await.unwrap(), "one");
    // It isn't the second's to remove.
    second.server.clean_up().await.unwrap();
    assert_eq!(names(&memory), [".nfs1"]);
    first.server.clean_up().await.unwrap();
    assert!(names(&memory).is_empty());
}

#[tokio::test]
async fn made_up_handles_are_refused() {
    let memory = Memory::new(1 << 20);
    memory.write("file", b"data").unwrap();
    let mut job = job(&memory).await;
    let file = job.nfs.lookup(&job.root, "file").await.unwrap();
    let real = file.data.to_vec();
    // The server's own part comes first. Then the mount, the number and the secret.
    for (at, what) in [(8, "mount"), (10, "number"), (18, "secret")] {
        let mut bytes = real.clone();
        bytes[at] ^= 1;
        let handle = super::client::handle(&bytes);
        let status = job.nfs.getattr(&handle).await.unwrap_err();
        assert_eq!(status, nfsstat3::NFS3ERR_STALE, "{what}");
        assert!(job.nfs.write(&handle, 0, b"x").await.is_err(), "{what}");
    }
    let worker = Worker {
        id_shift: 0,
        export_path: "/".into(),
        image_user: false,
    };
    let files = OpenFiles::open(&[Files::memory(&memory)]).unwrap();
    assert!(files.serve(&worker).is_err());
}
