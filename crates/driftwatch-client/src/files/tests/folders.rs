//! Ordinary use, what differs from a local disk, and the limits.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use driftwatch_nfs::nfs3_types::nfs3::{
    createhow3, createverf3, nfsstat3, nfstime3, sattr3, set_atime, set_mtime,
};

use super::client::{Nfs, mode, size};
use super::{EXPORT, Files, Job, Limits, OpenFiles, Worker, read};

#[tokio::test]
async fn files_are_live_both_ways() {
    let mut job = Job::new().await;
    let file = job.nfs.create(&job.root, "file", 0o644).await.unwrap();
    job.nfs.write(&file, 0, b"from the job").await.unwrap();
    assert_eq!(read(&job.path("file")), "from the job");
    fs::write(job.path("file"), "from the submitter").unwrap();
    assert_eq!(job.nfs.read(&file).await.unwrap(), "from the submitter");

    // A full WRITE and READ.
    let data: Vec<u8> = (0..1 << 20).map(|i: u32| (i / 7) as u8).collect();
    job.nfs.write(&file, 5, &data).await.unwrap();
    let (part, eof) = job.nfs.read_at(&file, 5, 1 << 20).await.unwrap();
    assert!(part == data && eof);
    let (part, eof) = job.nfs.read_at(&file, 0, 1 << 20).await.unwrap();
    assert!(part.len() == 1 << 20 && !eof);
    let (part, eof) = job.nfs.read_at(&file, 1 << 30, 100).await.unwrap();
    assert!(part.is_empty() && eof);

    // Larger than upstream allows.
    let info = job.nfs.fsinfo(&job.root).await.unwrap();
    assert_eq!(info.maxfilesize, i64::MAX as u64);
    let far = 200 << 30;
    job.nfs.write(&file, far, b"end").await.unwrap();
    assert_eq!(job.nfs.getattr(&file).await.unwrap().size, far + 3);
}

#[tokio::test]
async fn create_and_attributes() {
    let mut job = Job::new().await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let file = nfs.create(root, "file", 0o600).await.unwrap();
    nfs.write(&file, 0, b"data").await.unwrap();
    let exists = nfsstat3::NFS3ERR_EXIST;
    let again = nfs.create(root, "file", 0o600).await;
    assert_eq!(again.unwrap_err(), exists);
    // Without O_EXCL: the file stays, and only its size changes.
    let how = createhow3::UNCHECKED(mode(0o777));
    let same = nfs.create_how(root, "file", how).await.unwrap();
    assert_eq!(same.data, file.data);
    assert_eq!(nfs.getattr(&file).await.unwrap().mode, 0o600);
    assert_eq!(nfs.read(&file).await.unwrap(), "data");
    let how = createhow3::UNCHECKED(size(0));
    nfs.create_how(root, "file", how).await.unwrap();
    assert_eq!(nfs.read(&file).await.unwrap(), "");

    // With it: the same verifier means the same call.
    let how = |n| createhow3::EXCLUSIVE(createverf3([n; 8]));
    let file = nfs.create_how(root, "excl", how(1)).await.unwrap();
    let same = nfs.create_how(root, "excl", how(1)).await.unwrap();
    assert_eq!(same.data, file.data);
    let other = nfs.create_how(root, "excl", how(2)).await;
    assert_eq!(other.unwrap_err(), exists);

    let time = |seconds| nfstime3 {
        seconds,
        nseconds: 5,
    };
    let times = sattr3 {
        atime: set_atime::SET_TO_CLIENT_TIME(time(1000)),
        mtime: set_mtime::SET_TO_CLIENT_TIME(time(2000)),
        ..sattr3::default()
    };
    nfs.setattr(&file, times).await.unwrap();
    let seen = nfs.getattr(&file).await.unwrap();
    assert_eq!((seen.atime, seen.mtime), (time(1000), time(2000)));
    let real = fs::metadata(job.path("excl")).unwrap();
    assert_eq!((real.mtime(), real.mtime_nsec()), (2000, 5));

    // Not what the two calls are for.
    let (nfs, root) = (&mut job.nfs, &job.root);
    nfs.mkdir(root, "dir").await.unwrap();
    assert!(nfs.remove(root, "dir").await.is_err());
    assert!(nfs.rmdir(root, "file").await.is_err());
    let dir = nfs.lookup(root, "dir").await.unwrap();
    nfs.create(&dir, "x", 0o644).await.unwrap();
    let full = nfs.rmdir(root, "dir").await.unwrap_err();
    assert_eq!(full, nfsstat3::NFS3ERR_NOTEMPTY);
    nfs.remove(&dir, "x").await.unwrap();
    nfs.rmdir(root, "dir").await.unwrap();
}

#[tokio::test]
async fn lists_large_folders() {
    let mut job = Job::new().await;
    let mut names: Vec<String> = (0..2000).map(|i| format!("file-{i:04}")).collect();
    for name in &names {
        fs::write(job.path(name), name).unwrap();
    }
    names.splice(0..0, [".".to_owned(), "..".to_owned()]);
    for count in [1024, 32 << 10, 1 << 20] {
        let mut seen = job.nfs.names(&job.root, count).await.unwrap();
        seen.sort();
        assert!(seen == names, "{count}");
        let entries = job.nfs.list(&job.root, count).await.unwrap();
        let mut seen: Vec<_> = entries
            .iter()
            .map(|entry| String::from_utf8(entry.name.0.to_vec()).unwrap())
            .collect();
        seen.sort();
        assert!(seen == names, "{count}");
    }
    let entries = job.nfs.list(&job.root, 1 << 20).await.unwrap();
    let inside = fs::metadata(job.path("")).unwrap().ino();
    for entry in entries {
        let name = String::from_utf8(entry.name.0.to_vec()).unwrap();
        if name.starts_with('.') {
            // Not the inode of the folder outside.
            assert_eq!(entry.fileid, inside);
            continue;
        }
        let file = entry.name_handle.unwrap();
        assert_eq!(job.nfs.read(&file).await.unwrap(), name);
        assert_eq!(entry.name_attributes.unwrap().fileid, entry.fileid);
    }
}

#[tokio::test]
async fn several_folders_share_the_streams() {
    let mut job = Job::with(Limits::default(), |dir| {
        fs::create_dir(dir.join("a")).unwrap();
        fs::create_dir(dir.join("b")).unwrap();
        vec![Files::dir(dir.join("a")), Files::dir(dir.join("b"))]
    })
    .await;
    let b = job.nfs.mount(&format!("{EXPORT}/1")).await.unwrap();
    let (nfs, a) = (&mut job.nfs, &job.root);
    let in_a = nfs.create(a, "file", 0o644).await.unwrap();
    let in_b = nfs.create(&b, "file", 0o644).await.unwrap();
    nfs.write(&in_a, 0, b"a").await.unwrap();
    nfs.write(&in_b, 0, b"b").await.unwrap();
    // Otherwise the kernel takes them for the same file system.
    let (attr_a, attr_b) = (
        nfs.getattr(a).await.unwrap(),
        nfs.getattr(&b).await.unwrap(),
    );
    assert_ne!(attr_a.fsid, attr_b.fsid);
    let moved = nfs.rename((a, "file"), (&b, "moved")).await;
    assert_eq!(moved.unwrap_err(), nfsstat3::NFS3ERR_XDEV);
    assert_eq!(read(&job.path("a/file")), "a");
    assert_eq!(read(&job.path("b/file")), "b");
}

#[tokio::test]
async fn free_space_is_the_real_one() {
    let mut job = Job::new().await;
    let seen = job.nfs.fsstat(&job.root).await.unwrap();
    let real = rustix::fs::statvfs(job.path("")).unwrap();
    assert_eq!(seen.tbytes, real.f_blocks * real.f_frsize);
    assert!(seen.abytes <= seen.fbytes && seen.fbytes < seen.tbytes);
    assert_eq!(seen.tfiles, real.f_files);
}

/// A rename is two steps, on the disk and in the table. Calls for the file in between must still find it.
#[tokio::test]
async fn a_file_can_be_used_while_it_is_renamed() {
    let mut job = Job::new().await;
    let dir = job.nfs.mkdir(&job.root, "dir").await.unwrap();
    let file = job.nfs.create(&dir, "file", 0o644).await.unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let users: Vec<_> = (0..3)
        .map(|_| {
            let (mut nfs, file, stop) = (Nfs::connect(&job.server), file.clone(), stop.clone());
            let root = job.root.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    nfs.write(&file, 0, b"data").await.unwrap();
                    assert_eq!(nfs.read(&file).await.unwrap(), "data");
                    nfs.list(&root, 4096).await.unwrap();
                }
            })
        })
        .collect();
    for _ in 0..300 {
        let (nfs, root) = (&mut job.nfs, &job.root);
        nfs.rename((&dir, "file"), (&dir, "other")).await.unwrap();
        nfs.rename((root, "dir"), (root, "elsewhere"))
            .await
            .unwrap();
        nfs.rename((root, "elsewhere"), (root, "dir"))
            .await
            .unwrap();
        nfs.rename((&dir, "other"), (&dir, "file")).await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for user in users {
        user.await.unwrap();
    }
}

#[tokio::test]
async fn only_the_jobs_own_nfs_files_are_removed() {
    let mut job = Job::new().await;
    fs::write(job.path(".nfs0001"), "someone else's").unwrap();
    for name in ["left", "closed", "replaced", "kept"] {
        fs::write(job.path(name), name).unwrap();
    }
    let (nfs, root) = (&mut job.nfs, &job.root);
    // Deleted while open, and the job was killed.
    let left = nfs.lookup(root, "left").await.unwrap();
    nfs.rename((root, "left"), (root, ".nfs0002"))
        .await
        .unwrap();
    nfs.write(&left, 0, b"still").await.unwrap();
    // Deleted while open, then closed.
    nfs.rename((root, "closed"), (root, ".nfs0003"))
        .await
        .unwrap();
    nfs.remove(root, ".nfs0003").await.unwrap();
    // Something else has the name now.
    nfs.rename((root, "replaced"), (root, ".nfs0004"))
        .await
        .unwrap();
    fs::remove_file(job.temp.0.join("in/.nfs0004")).unwrap();
    fs::write(job.temp.0.join("in/.nfs0004"), "new").unwrap();
    // Renamed again.
    nfs.rename((root, "kept"), (root, ".nfs0005"))
        .await
        .unwrap();
    nfs.rename((root, ".nfs0005"), (root, "kept"))
        .await
        .unwrap();

    job.server.clean_up().await.unwrap();
    let mut names: Vec<_> = fs::read_dir(job.path(""))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, [".nfs0001", ".nfs0004", "kept"]);
}

#[tokio::test]
async fn syncs_few_and_many_files() {
    let mut job = Job::within(Limits {
        handles: 400,
        ..Limits::default()
    })
    .await;
    job.server.sync().await.unwrap();
    for count in [3, 300, 1000] {
        for i in 0..count {
            let name = format!("{count}-{i}");
            let file = job.nfs.create(&job.root, &name, 0o400).await.unwrap();
            job.nfs.write(&file, 0, b"data").await.unwrap();
        }
        // One is gone by then.
        fs::remove_file(job.path(&format!("{count}-0"))).unwrap();
        job.server.sync().await.unwrap();
    }
}

#[tokio::test]
async fn forgotten_handles_are_looked_up_again() {
    let mut job = Job::within(Limits {
        handles: 50,
        open_files: 4,
        ..Limits::default()
    })
    .await;
    let dir = job.nfs.mkdir(&job.root, "dir").await.unwrap();
    let mut files = Vec::new();
    for i in 0..200 {
        let name = format!("{i}");
        let file = job.nfs.create(&dir, &name, 0o644).await.unwrap();
        job.nfs.write(&file, 0, name.as_bytes()).await.unwrap();
        files.push(file);
    }
    let gone = job.nfs.read(&files[0]).await.unwrap_err();
    assert_eq!(gone, nfsstat3::NFS3ERR_STALE);
    assert_eq!(job.nfs.read(&files[199]).await.unwrap(), "199");
    // The folders were used all the time.
    let file = job.nfs.lookup(&dir, "0").await.unwrap();
    assert_eq!(job.nfs.read(&file).await.unwrap(), "0");
    assert_eq!(job.nfs.list(&dir, 8192).await.unwrap().len(), 202);
}

/// An app may use a runtime with one thread. A call that blocks must not stop it.
#[tokio::test(flavor = "current_thread")]
async fn a_slow_disk_doesnt_stop_the_app() {
    let mut job = Job::new().await;
    let file = job.nfs.create(&job.root, "file", 0o644).await.unwrap();
    job.gate().hold_next("write");
    let call = job.nfs.write_call(&file, 0, b"slow");
    job.nfs.send(&call).await;
    job.gate().is_held().await;
    let mut other = Nfs::connect(&job.server);
    assert_eq!(other.read(&file).await.unwrap(), "");
    job.gate().open();
    job.nfs.answer(&call).await;
    assert_eq!(other.read(&file).await.unwrap(), "slow");
}

#[test]
fn says_what_is_wrong_with_a_folder() {
    let missing = OpenFiles::open(&[Files::dir("/does/not/exist")]);
    let message = missing.err().unwrap().to_string();
    assert!(message.contains("/does/not/exist"), "{message}");
    assert!(OpenFiles::open(&[Files::dir("/etc/passwd")]).is_err());
    let worker = |export_path: &str| Worker {
        id_shift: 0,
        export_path: export_path.into(),
        image_user: false,
    };
    for path in ["", "/"] {
        let files = OpenFiles::open(&[Files::dir("/")]).unwrap();
        assert!(files.serve(&worker(path)).is_err());
    }
}
