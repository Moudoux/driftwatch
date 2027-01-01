//! Files that the submitter owns, but whose mode is in the way.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use driftwatch_nfs::nfs3_types::nfs3::nfs_fh3;

use super::client::{Nfs, mode, size};
use super::{Files, Job, Limits, is_root, read};

fn bits(path: &std::path::Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

/// A program makes many files with a mode that forbids writing, and then writes to them through the descriptors it has, as
/// git does. Files 444 and 000 are the ones that the prototype lost.
#[tokio::test]
async fn more_read_only_files_than_the_cache_holds() {
    for open_files in [0, 4, Limits::default().open_files] {
        let mut job = Job::within(Limits {
            open_files,
            ..Limits::default()
        })
        .await;
        let count = open_files + 20;
        for file_mode in [0o444, 0o000] {
            let mut files: Vec<(String, nfs_fh3)> = Vec::new();
            for i in 0..count {
                let name = format!("{file_mode:o}-{i}");
                let file = job.nfs.create(&job.root, &name, file_mode).await.unwrap();
                files.push((name, file));
            }
            for (name, file) in &files {
                job.nfs.write(file, 0, name.as_bytes()).await.unwrap();
            }
            for (name, file) in &files {
                assert_eq!(job.nfs.getattr(file).await.unwrap().mode, file_mode);
                assert_eq!(&job.nfs.read(file).await.unwrap(), name);
                assert_eq!(bits(&job.path(name)), file_mode);
            }
            // Cut to size, like ftruncate on a descriptor.
            job.nfs.setattr(&files[0].1, size(2)).await.unwrap();
            assert_eq!(job.nfs.getattr(&files[0].1).await.unwrap().size, 2);
            assert!(job.server.mounts.disks.open_files() <= open_files);
        }
        job.server.sync().await.unwrap();
        fs::set_permissions(job.path("0-1"), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read(&job.path("0-1")), "0-1");
    }
}

/// While a file's mode is changed for a moment, no other call may see that mode, or keep it.
#[tokio::test]
async fn nobody_sees_the_mode_in_between() {
    if is_root() {
        return;
    }
    let mut job = Job::within(Limits {
        open_files: 0,
        ..Limits::default()
    })
    .await;
    let file = job.nfs.create(&job.root, "file", 0o000).await.unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|_| {
            let (mut nfs, file, stop) = (Nfs::connect(&job.server), file.clone(), stop.clone());
            tokio::spawn(async move {
                let mut writes = 0;
                while !stop.load(Ordering::Relaxed) {
                    nfs.write(&file, 0, b"data").await.unwrap();
                    writes += 1;
                }
                writes
            })
        })
        .collect();
    for i in 0..500 {
        assert_eq!(job.nfs.getattr(&file).await.unwrap().mode, 0);
        assert_eq!(job.nfs.access(&file).await.unwrap(), 0);
        if i % 10 == 0 {
            job.nfs.setattr(&file, mode(0)).await.unwrap();
        }
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        assert!(writer.await.unwrap() > 0);
    }
    assert_eq!(bits(&job.path("file")), 0);
}

#[tokio::test]
async fn a_read_only_folder_makes_no_exception() {
    if is_root() {
        return;
    }
    let mut job = Job::with(Limits::default(), |dir| vec![Files::dir(dir).read_only()]).await;
    fs::write(job.path("file"), "data").unwrap();
    fs::set_permissions(job.path("file"), fs::Permissions::from_mode(0o000)).unwrap();
    let changed = || {
        fs::metadata(job.temp.0.join("in/file"))
            .unwrap()
            .ctime_nsec()
    };
    let before = changed();
    let file = job.nfs.lookup(&job.root, "file").await.unwrap();
    assert!(job.nfs.read(&file).await.is_err());
    assert!(job.nfs.write(&file, 0, b"x").await.is_err());
    assert_eq!(changed(), before);
}

#[tokio::test]
async fn others_files_stay_closed() {
    // Root's, and not readable by others.
    if is_root() || fs::File::open("/etc/shadow").is_ok() || !fs::exists("/etc/shadow").unwrap() {
        return;
    }
    let mut job = Job::with(Limits::default(), |_| vec![Files::dir("/etc")]).await;
    let file = job.nfs.lookup(&job.root, "shadow").await.unwrap();
    assert!(job.nfs.read_at(&file, 0, 1).await.is_err());
    assert!(job.nfs.write(&file, 0, b"").await.is_err());
}
