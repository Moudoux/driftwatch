//! Who may call, what they see, and what is refused.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use driftwatch_nfs::nfs3_types::nfs3::{
    ACCESS3_DELETE, ACCESS3_EXECUTE, ACCESS3_EXTEND, ACCESS3_LOOKUP, ACCESS3_MODIFY, ACCESS3_READ,
    createhow3, createverf3, nfsstat3, sattr3, set_gid3, set_uid3,
};

use super::client::{Nfs, mode, size};
use super::{EXPORT, Files, Job, Limits, SHIFT, is_root, my_gid, my_uid, read};

const NOBODY: u32 = SHIFT + 65_534;

#[tokio::test]
async fn only_the_job_and_its_mount_may_call() {
    let job = Job::new().await;
    let mut nfs = Nfs::connect(&job.server);
    // The job's user, the keeper, and the worker's kernel with and without a user.
    for uid in [Some(SHIFT + my_uid()), Some(SHIFT), Some(0), None] {
        nfs.uid = uid;
        assert!(nfs.is_served().await, "{uid:?}");
        assert!(nfs.mount(&format!("{EXPORT}/0")).await.is_ok(), "{uid:?}");
        assert!(nfs.getattr(&job.root).await.is_ok(), "{uid:?}");
    }
    // Others on the worker, and other users in the container.
    for uid in [1, 999, SHIFT + 999, NOBODY, u32::MAX] {
        nfs.uid = Some(uid);
        assert!(!nfs.is_served().await, "{uid}");
    }
    if !is_root() {
        nfs.uid = Some(my_uid());
        assert!(!nfs.is_served().await);
    }
    // Being refused doesn't end the connection.
    nfs.uid = Some(SHIFT);
    assert!(nfs.is_served().await);
}

#[tokio::test]
async fn the_images_user_is_the_first_that_calls() {
    let job = Job::of_the_image().await;
    let mut nfs = Nfs::connect(&job.server);
    fs::write(job.path("private"), "secret").unwrap();
    fs::set_permissions(job.path("private"), fs::Permissions::from_mode(0o600)).unwrap();
    // Before the job, the worker's kernel and the keeper. Nobody outside the container gets to be its user.
    for uid in [Some(0), None, Some(SHIFT)] {
        nfs.uid = uid;
        assert!(nfs.getattr(&job.root).await.is_ok(), "{uid:?}");
    }
    for uid in [1, 1234, SHIFT - 1, SHIFT + 65_536, u32::MAX] {
        nfs.uid = Some(uid);
        assert!(!nfs.is_served().await, "{uid}");
    }
    nfs.uid = Some(SHIFT);
    let owner = nfs.getattr(&job.root).await.unwrap();
    assert_eq!((owner.uid, owner.gid), (SHIFT, SHIFT));

    let uid = SHIFT + 1234;
    nfs.uid = Some(uid);
    let file = nfs.lookup(&job.root, "private").await.unwrap();
    assert_eq!(nfs.read(&file).await.unwrap(), "secret");
    let owner = nfs.getattr(&file).await.unwrap();
    assert_eq!((owner.uid, owner.gid), (uid, uid));

    // From then on, no other one, on any connection. Not even the submitter's own id.
    let mut other = Nfs::connect(&job.server);
    for uid in [SHIFT + 1235, SHIFT + my_uid(), NOBODY, 1234] {
        other.uid = Some(uid);
        // Container root may always call, and that is this process's user if it is root.
        assert_eq!(other.is_served().await, uid == SHIFT, "{uid}");
    }
    for uid in [Some(uid), Some(SHIFT), Some(0), None] {
        other.uid = uid;
        assert!(other.is_served().await, "{uid:?}");
    }
}

#[tokio::test]
async fn what_the_images_user_makes_is_the_submitters() {
    let mut job = Job::of_the_image().await;
    let uid = SHIFT + 1234;
    job.nfs.uid = Some(uid);
    let chown = |uid| sattr3 {
        uid: set_uid3::Some(uid),
        ..sattr3::default()
    };
    let (nfs, root) = (&mut job.nfs, &job.root);
    let file = nfs.create(root, "file", 0o600).await.unwrap();
    assert_eq!(nfs.getattr(&file).await.unwrap().uid, uid);
    nfs.setattr(&file, chown(uid)).await.unwrap();
    for other in [0, SHIFT, SHIFT + 1235, NOBODY] {
        let refused = nfs.setattr(&file, chown(other)).await.unwrap_err();
        assert_eq!(refused, nfsstat3::NFS3ERR_PERM, "{other}");
    }
    let real = fs::metadata(job.path("file")).unwrap();
    assert_eq!((real.uid(), real.mode() & 0o777), (my_uid(), 0o600));
}

#[tokio::test]
async fn files_belong_to_the_job_or_to_nobody() {
    let mut job = Job::with(Limits::default(), |dir| {
        vec![Files::dir(dir), Files::dir("/usr").read_only()]
    })
    .await;
    let (uid, gid) = (SHIFT + my_uid(), SHIFT + my_gid());
    let (nfs, root) = (&mut job.nfs, &job.root);
    let file = nfs.create(root, "file", 0o640).await.unwrap();
    let seen = nfs.getattr(&file).await.unwrap();
    assert_eq!((seen.uid, seen.gid, seen.mode), (uid, gid, 0o640));
    // The umask of this process, which isn't 0, had no part in it.
    let open = nfs.create(root, "open", 0o666).await.unwrap();
    assert_eq!(nfs.getattr(&open).await.unwrap().mode, 0o666);
    let real = fs::metadata(job.temp.0.join("in/file")).unwrap();
    assert_eq!(real.uid(), my_uid());

    let usr = nfs.mount(&format!("{EXPORT}/1")).await.unwrap();
    let seen = nfs.getattr(&usr).await.unwrap();
    let owner = if is_root() { uid } else { NOBODY };
    assert_eq!(seen.uid, owner);
}

#[tokio::test]
async fn chown_works_as_for_the_submitter() {
    let mut job = Job::new().await;
    let (uid, gid) = (SHIFT + my_uid(), SHIFT + my_gid());
    let (nfs, root) = (&mut job.nfs, &job.root);
    let file = nfs.create(root, "file", 0o644).await.unwrap();
    let chown = |uid: Option<u32>, gid: Option<u32>| sattr3 {
        uid: uid.map_or(set_uid3::None, set_uid3::Some),
        gid: gid.map_or(set_gid3::None, set_gid3::Some),
        ..sattr3::default()
    };
    for (uid, gid) in [(Some(uid), None), (None, Some(gid)), (Some(uid), Some(gid))] {
        nfs.setattr(&file, chown(uid, gid)).await.unwrap();
    }
    let refused = nfsstat3::NFS3ERR_PERM;
    for (uid, gid) in [
        (Some(0), None),
        (Some(uid + 1), None),
        (Some(NOBODY), None),
        (None, Some(0)),
        (None, Some(gid + 1)),
        (Some(uid), Some(gid + 1)),
    ] {
        let result = nfs.setattr(&file, chown(uid, gid)).await;
        assert_eq!(result.unwrap_err(), refused);
    }
    // And nothing else in the same call happens.
    let both = sattr3 {
        mode: mode(0o600).mode,
        size: size(9).size,
        ..chown(Some(0), None)
    };
    assert_eq!(nfs.setattr(&file, both).await.unwrap_err(), refused);
    let seen = nfs.getattr(&file).await.unwrap();
    assert_eq!((seen.mode, seen.size, seen.uid), (0o644, 0, uid));
}

#[tokio::test]
async fn hard_links_and_fifos_are_refused() {
    let mut job = Job::new().await;
    let (nfs, root) = (&mut job.nfs, &job.root);
    let file = nfs.create(root, "file", 0o644).await.unwrap();
    let refused = nfsstat3::NFS3ERR_PERM;
    assert_eq!(nfs.link(&file, root, "link").await.unwrap_err(), refused);
    assert_eq!(nfs.mkfifo(root, "fifo").await.unwrap_err(), refused);
    assert_eq!(fs::read_dir(job.path("")).unwrap().count(), 1);
}

#[tokio::test]
async fn access_goes_by_what_the_submitter_may_do() {
    if is_root() {
        return;
    }
    let mut job = Job::new().await;
    fs::create_dir(job.path("dir")).unwrap();
    for (bits, granted) in [
        (0o644, ACCESS3_READ | ACCESS3_MODIFY | ACCESS3_EXTEND),
        (0o444, ACCESS3_READ),
        (0o000, 0),
        (0o100, ACCESS3_EXECUTE),
        // The owner's bits count, not the others'.
        (0o077, 0),
    ] {
        fs::write(job.path("file"), "").unwrap();
        fs::set_permissions(job.path("file"), fs::Permissions::from_mode(bits)).unwrap();
        let file = job.nfs.lookup(&job.root, "file").await.unwrap();
        let all = ACCESS3_READ | ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_EXECUTE;
        assert_eq!(
            job.nfs.access(&file).await.unwrap() & all,
            granted,
            "{bits:o}"
        );
        fs::remove_file(job.path("file")).unwrap();
    }
    let change = ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE;
    for (bits, granted) in [
        (0o755, ACCESS3_READ | ACCESS3_LOOKUP | change),
        (0o555, ACCESS3_READ | ACCESS3_LOOKUP),
        (0o311, ACCESS3_LOOKUP | change),
    ] {
        fs::set_permissions(job.path("dir"), fs::Permissions::from_mode(bits)).unwrap();
        let dir = job.nfs.lookup(&job.root, "dir").await.unwrap();
        let seen = job.nfs.access(&dir).await.unwrap() & !ACCESS3_EXECUTE;
        assert_eq!(seen, granted, "{bits:o}");
    }
    // What the operating system refuses stays refused.
    fs::set_permissions(job.path("dir"), fs::Permissions::from_mode(0o555)).unwrap();
    let dir = job.nfs.lookup(&job.root, "dir").await.unwrap();
    let refused = job.nfs.create(&dir, "new", 0o644).await.unwrap_err();
    assert_eq!(refused, nfsstat3::NFS3ERR_ACCES);
    fs::set_permissions(job.path("dir"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn a_read_only_folder_cant_change() {
    let mut job = Job::with(Limits::default(), |dir| {
        // The same folder twice: only the way in counts.
        vec![Files::dir(&dir).read_only(), Files::dir(&dir)]
    })
    .await;
    let writable = job.nfs.mount(&format!("{EXPORT}/1")).await.unwrap();
    fs::write(job.path("file"), "data").unwrap();
    fs::create_dir(job.path("dir")).unwrap();
    let (nfs, root) = (&mut job.nfs, &job.root);
    let file = nfs.lookup(root, "file").await.unwrap();
    let refused = nfsstat3::NFS3ERR_ROFS;
    let verifier = createhow3::EXCLUSIVE(createverf3([1; 8]));
    for result in [
        nfs.write(&file, 0, b"x").await,
        nfs.setattr(&file, size(0)).await,
        nfs.setattr(&file, mode(0o600)).await,
        nfs.create(root, "new", 0o644).await.map(drop),
        nfs.create_how(root, "new", verifier).await.map(drop),
        nfs.create_how(root, "file", createhow3::UNCHECKED(size(0)))
            .await
            .map(drop),
        nfs.mkdir(root, "new").await.map(drop),
        nfs.symlink(root, "new", "x").await.map(drop),
        nfs.remove(root, "file").await,
        nfs.rmdir(root, "dir").await,
        nfs.rename((root, "file"), (root, "new")).await,
        nfs.rename((root, "file"), (&writable, "new")).await,
        nfs.rename((&writable, "file"), (root, "new")).await,
        nfs.link(&file, root, "new").await,
        nfs.mkfifo(root, "new").await,
    ] {
        assert_eq!(result.unwrap_err(), refused);
    }
    let change = ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE;
    assert_eq!(nfs.access(root).await.unwrap() & change, 0);
    assert_eq!(nfs.access(&file).await.unwrap(), ACCESS3_READ);
    assert_eq!(nfs.read(&file).await.unwrap(), "data");
    assert_eq!(read(&job.path("file")), "data");
    assert_eq!(fs::read_dir(job.path("")).unwrap().count(), 2);

    // The other mount of it can.
    let file = job.nfs.lookup(&writable, "file").await.unwrap();
    job.nfs.write(&file, 0, b"new!").await.unwrap();
    assert_eq!(read(&job.path("file")), "new!");
}
