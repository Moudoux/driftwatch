//! Staying inside the folder, and noticing when something else is at a path.

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::time::Duration;

use driftwatch_nfs::nfs3_types::nfs3::{createhow3, ftype3, nfs_fh3, nfsstat3};

use super::client::{Nfs, mode, size};
use super::{EXPORT, Job, read};

const STALE: nfsstat3 = nfsstat3::NFS3ERR_STALE;

#[tokio::test]
async fn symlinks_are_sent_and_never_followed() {
    let mut job = Job::new().await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let outside = job.temp.0.join("out");
    for (name, target) in [
        ("absolute", outside.to_str().unwrap()),
        ("relative", "../out"),
        ("file", "../out/secret"),
    ] {
        symlink(target, job.temp.0.join("in").join(name)).unwrap();
        let link = nfs.lookup(root, name).await.unwrap();
        assert_eq!(nfs.getattr(&link).await.unwrap().type_, ftype3::NF3LNK);
        assert_eq!(nfs.readlink(&link).await.unwrap(), target);
        // As a folder.
        let refused = nfsstat3::NFS3ERR_NOTDIR;
        assert_eq!(nfs.lookup(&link, "secret").await.unwrap_err(), refused);
        assert!(nfs.create(&link, "new", 0o644).await.is_err());
        assert!(nfs.mkdir(&link, "new").await.is_err());
        assert!(nfs.remove(&link, "secret").await.is_err());
        assert!(nfs.rename((root, name), (&link, "new")).await.is_err());
        assert!(nfs.list(&link, 4096).await.is_err());
        // As a file.
        assert!(nfs.read(&link).await.is_err());
        assert!(nfs.write(&link, 0, b"x").await.is_err());
        assert!(nfs.setattr(&link, size(0)).await.is_err());
        assert!(nfs.setattr(&link, mode(0o600)).await.is_err());
        // By name, with O_CREAT.
        let how = createhow3::UNCHECKED(size(0));
        assert!(nfs.create_how(root, name, how).await.is_err());
    }
    // One that the job makes leads nowhere either.
    let link = nfs.symlink(root, "mine", "/etc/passwd").await.unwrap();
    assert_eq!(nfs.readlink(&link).await.unwrap(), "/etc/passwd");
    assert!(nfs.read(&link).await.is_err());

    assert_eq!(fs::read_dir(job.outside()).unwrap().count(), 1);
    assert_eq!(read(&job.outside().join("secret")), "secret");
}

#[tokio::test]
async fn names_cant_lead_elsewhere() {
    let mut job = Job::new().await;
    fs::write(job.path("a"), "a").unwrap();
    let (nfs, root) = (&mut job.nfs, &job.root);
    let dir = nfs.mkdir(root, "dir").await.unwrap();
    // The folder above the root is the root itself.
    assert_eq!(nfs.lookup(&dir, "..").await.unwrap().data, root.data);
    assert_eq!(nfs.lookup(root, "..").await.unwrap().data, root.data);
    assert_eq!(nfs.lookup(root, ".").await.unwrap().data, root.data);
    let outside = nfs.lookup(root, "..").await.unwrap();
    assert!(nfs.lookup(&outside, "out").await.is_err());

    for name in [
        "../out/secret",
        "dir/../../out/secret",
        "/etc/passwd",
        "a\0b",
        "",
    ] {
        assert!(nfs.lookup(root, name).await.is_err(), "{name:?}");
    }
    for name in ["..", ".", "../out/new", "dir/new", "/tmp/new", "a\0b", ""] {
        let refused = nfsstat3::NFS3ERR_INVAL;
        assert_eq!(nfs.create(root, name, 0o644).await.unwrap_err(), refused);
        assert_eq!(nfs.mkdir(root, name).await.unwrap_err(), refused);
        assert_eq!(nfs.symlink(root, name, "x").await.unwrap_err(), refused);
        assert_eq!(nfs.remove(root, name).await.unwrap_err(), refused);
        assert_eq!(nfs.rmdir(root, name).await.unwrap_err(), refused);
        for (from, to) in [(name, "b"), ("a", name)] {
            let renamed = nfs.rename((root, from), (root, to)).await;
            assert_eq!(renamed.unwrap_err(), refused);
        }
    }
    let long = "x".repeat(256);
    let refused = nfsstat3::NFS3ERR_NAMETOOLONG;
    assert_eq!(nfs.lookup(root, &long).await.unwrap_err(), refused);
    assert_eq!(fs::read_dir(job.outside()).unwrap().count(), 1);
    assert_eq!(fs::read_dir(job.path("")).unwrap().count(), 2);
}

#[tokio::test]
async fn only_the_right_path_can_be_mounted() {
    let mut job = Job::new().await;
    fs::create_dir(job.path("dir")).unwrap();
    for path in [
        "/",
        "",
        EXPORT,
        "/0",
        "/wrong/0",
        &format!("{EXPORT}/"),
        &format!("{EXPORT}/1"),
        &format!("{EXPORT}/00"),
        &format!("{EXPORT}/0/dir"),
        &format!("{EXPORT}/0/../.."),
        &format!("{EXPORT}0"),
    ] {
        assert!(job.nfs.mount(path).await.is_err(), "{path}");
    }
    assert_eq!(job.nfs.exports().await, 0);
}

#[tokio::test]
async fn a_folder_that_became_a_symlink_is_stale() {
    let mut job = Job::new().await;
    fs::create_dir(job.path("dir")).unwrap();
    fs::write(job.path("dir/secret"), "mine").unwrap();
    let dir = job.nfs.lookup(&job.root, "dir").await.unwrap();
    let file = job.nfs.lookup(&dir, "secret").await.unwrap();
    // Both descriptors are open.
    assert_eq!(job.nfs.read(&file).await.unwrap(), "mine");
    job.nfs.write(&file, 0, b"mine").await.unwrap();

    fs::rename(job.path("dir"), job.path("moved")).unwrap();
    symlink(job.outside(), job.path("dir")).unwrap();
    assert_eq!(job.nfs.getattr(&dir).await.unwrap_err(), STALE);
    assert_eq!(job.nfs.lookup(&dir, "secret").await.unwrap_err(), STALE);
    assert_eq!(job.nfs.create(&dir, "new", 0o644).await.unwrap_err(), STALE);
    assert_eq!(job.nfs.read(&file).await.unwrap_err(), STALE);
    assert_eq!(job.nfs.write(&file, 0, b"evil").await.unwrap_err(), STALE);
    assert_eq!(job.nfs.setattr(&file, size(0)).await.unwrap_err(), STALE);
    assert_eq!(read(&job.outside().join("secret")), "secret");
    assert_eq!(fs::read_dir(job.outside()).unwrap().count(), 1);

    // Another folder with the same name isn't the same one.
    fs::remove_file(job.path("dir")).unwrap();
    fs::create_dir(job.path("dir")).unwrap();
    fs::write(job.path("dir/secret"), "other").unwrap();
    assert_eq!(job.nfs.getattr(&dir).await.unwrap_err(), STALE);
    assert_eq!(job.nfs.read(&file).await.unwrap_err(), STALE);
    // Moved back, it is.
    fs::remove_dir_all(job.path("dir")).unwrap();
    fs::rename(job.path("moved"), job.path("dir")).unwrap();
    assert_eq!(job.nfs.read(&file).await.unwrap(), "mine");
}

/// The file is the same one, but the way to it leads through the outside.
#[tokio::test]
async fn a_folder_that_was_moved_out_is_stale() {
    let mut job = Job::new().await;
    fs::create_dir(job.path("dir")).unwrap();
    fs::write(job.path("dir/file"), "mine").unwrap();
    let dir = job.nfs.lookup(&job.root, "dir").await.unwrap();
    let file = job.nfs.lookup(&dir, "file").await.unwrap();
    assert_eq!(job.nfs.read(&file).await.unwrap(), "mine");
    for target in ["../out/dir", job.outside().join("dir").to_str().unwrap()] {
        fs::rename(job.path("dir"), job.outside().join("dir")).unwrap();
        symlink(target, job.path("dir")).unwrap();
        assert_eq!(job.nfs.read(&file).await.unwrap_err(), STALE);
        assert_eq!(job.nfs.write(&file, 0, b"x").await.unwrap_err(), STALE);
        assert_eq!(job.nfs.lookup(&dir, "file").await.unwrap_err(), STALE);
        fs::remove_file(job.path("dir")).unwrap();
        fs::rename(job.outside().join("dir"), job.path("dir")).unwrap();
        assert_eq!(job.nfs.read(&file).await.unwrap(), "mine");
    }
}

#[tokio::test]
async fn renamed_folders_keep_what_is_below_them() {
    let mut job = Job::new().await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let a = nfs.mkdir(root, "a").await.unwrap();
    let b = nfs.mkdir(root, "b").await.unwrap();
    let deep = nfs.mkdir(&a, "deep").await.unwrap();
    let file = nfs.create(&deep, "file", 0o644).await.unwrap();
    nfs.write(&file, 0, b"one").await.unwrap();
    nfs.rename((root, "a"), (&b, "c")).await.unwrap();
    nfs.write(&file, 3, b" two").await.unwrap();
    assert_eq!(nfs.read(&file).await.unwrap(), "one two");
    nfs.create(&deep, "more", 0o644).await.unwrap();
    assert_eq!(nfs.lookup(&a, "..").await.unwrap().data, b.data);
    assert_eq!(nfs.lookup(&b, "c").await.unwrap().data, a.data);
    assert_eq!(read(&job.path("b/c/deep/file")), "one two");
    assert!(job.path("b/c/deep/more").exists());
}

async fn is_stale(job: &mut Job, old: &nfs_fh3) {
    assert_eq!(job.nfs.getattr(old).await.unwrap_err(), STALE);
    assert_eq!(job.nfs.read(old).await.unwrap_err(), STALE);
    assert_eq!(job.nfs.write(old, 0, b"old").await.unwrap_err(), STALE);
    assert_eq!(job.nfs.setattr(old, size(0)).await.unwrap_err(), STALE);
    assert_eq!(read(&job.path("file")), "new");
    let new = job.nfs.lookup(&job.root, "file").await.unwrap();
    assert_ne!(new.data, old.data);
    assert_eq!(job.nfs.read(&new).await.unwrap(), "new");
}

/// Writes "old" and looks it up, with or without descriptors of it in the cache.
async fn old_file(job: &mut Job, open: bool) -> nfs_fh3 {
    fs::write(job.path("file"), "old").unwrap();
    let old = job.nfs.lookup(&job.root, "file").await.unwrap();
    if open {
        assert_eq!(job.nfs.read(&old).await.unwrap(), "old");
        job.nfs.write(&old, 0, b"old").await.unwrap();
    }
    old
}

#[tokio::test]
async fn a_file_replaced_by_a_rename_is_stale() {
    let mut job = Job::new().await;
    for open in [false, true] {
        let old = old_file(&mut job, open).await;
        fs::write(job.path("new"), "new").unwrap();
        fs::rename(job.path("new"), job.path("file")).unwrap();
        is_stale(&mut job, &old).await;
    }
}

/// ext4 gives the inode number of a deleted file to the next new one, so without the time of creation they look the same.
#[tokio::test]
async fn a_new_file_with_the_old_inode_number_is_stale() {
    let mut job = Job::new().await;
    let inode = |job: &Job| fs::metadata(job.path("file")).unwrap().ino();
    for open in [false, true] {
        let mut reused = false;
        // Another process may take the number first. A tmpfs never uses one again.
        for _ in 0..50 {
            let old = old_file(&mut job, open).await;
            let before = inode(&job);
            // Long enough for a clock that moves with the timer.
            tokio::time::sleep(Duration::from_millis(10)).await;
            fs::remove_file(job.path("file")).unwrap();
            fs::write(job.path("file"), "new").unwrap();
            reused = inode(&job) == before;
            is_stale(&mut job, &old).await;
            fs::remove_file(job.path("file")).unwrap();
            if reused {
                break;
            }
        }
        if !reused {
            println!("this file system doesn't use inode numbers again");
        }
    }
}

#[tokio::test]
async fn made_up_handles_are_refused() {
    let mut job = Job::new().await;
    let bytes = job.root.data.to_vec();
    for i in 0..bytes.len() {
        let mut other = bytes.clone();
        other[i] ^= 1;
        let handle = super::client::handle(&other);
        assert!(job.nfs.getattr(&handle).await.is_err(), "byte {i}");
    }
    for length in [0, 1, 8, 19] {
        let handle = super::client::handle(&bytes[..length]);
        assert!(job.nfs.getattr(&handle).await.is_err());
    }
    // The job's other streams know the same handles.
    let mut other = Nfs::connect(&job.server);
    assert!(other.getattr(&job.root).await.is_ok());
}
