//! What belongs to the job and not to one of its folders: who may call, and under which path everything is.

use std::io;
use std::sync::OnceLock;

use driftwatch_nfs::nfs3_types::nfs3::nfsstat3;
use driftwatch_nfs::nfs3_types::rpc::auth_unix;

use super::Worker;

pub(super) type Res<T> = Result<T, nfsstat3>;

/// What the kernel renames a file to that is deleted while it is open.
pub(super) const SILLY: &[u8] = b".nfs";

/// How many ids containers have if Docker shifts them.
const CONTAINER_IDS: u32 = 65_536;

pub(super) struct Common {
    export_path: Vec<u8>,
    /// The submitter's user and group.
    pub me: (u32, u32),
    /// The job's, as the worker's kernel sees them. With the image's own user, they are known from its first call on.
    job: OnceLock<(u32, u32)>,
    pub id_shift: u32,
    #[cfg(test)]
    pub gate: super::tests::Gate,
}

impl Common {
    pub fn new(worker: &Worker) -> io::Result<Self> {
        let export_path = worker.export_path.trim_matches('/');
        if export_path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the export path is empty",
            ));
        }
        let me = (
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        );
        let shifted = |id: u32| worker.id_shift.wrapping_add(id);
        Ok(Self {
            export_path: format!("/{export_path}").into_bytes(),
            me,
            job: if worker.image_user {
                OnceLock::new()
            } else {
                (shifted(me.0), shifted(me.1)).into()
            },
            id_shift: worker.id_shift,
            #[cfg(test)]
            gate: super::tests::Gate::default(),
        })
    }

    /// Which of the job's mounts is exported at this path.
    pub fn mount(&self, path: &[u8], mounts: usize) -> Option<usize> {
        let n = path.strip_prefix(&*self.export_path)?.strip_prefix(b"/")?;
        (0..mounts).find(|i| i.to_string().as_bytes() == n)
    }

    /// Who the submitter's files belong to in the job. Container root, until another user is known.
    pub fn job(&self) -> (u32, u32) {
        let root = (self.id_shift, self.id_shift);
        self.job.get().copied().unwrap_or(root)
    }

    /// The job's user, container root (the keeper), and the worker's own kernel, as root or without a user.
    pub fn may_call(&self, auth: Option<&auth_unix>) -> bool {
        auth.is_none_or(|auth| [0, self.id_shift].contains(&auth.uid) || self.is_job(auth))
    }

    /// Whether this is the job's user. All processes of a job have the same one, since they have no capabilities and gain no
    /// privileges. With the image's own user, it is the first one that calls: before the job starts, only root uses its mounts.
    fn is_job(&self, auth: &auth_unix) -> bool {
        let in_container = self.id_shift == 0
            || (self.id_shift..self.id_shift.saturating_add(CONTAINER_IDS)).contains(&auth.uid);
        let job = match self.job.get() {
            Some(job) => job,
            None if in_container => self.job.get_or_init(|| (auth.uid, auth.gid)),
            None => return false,
        };
        job.0 == auth.uid
    }

    /// Where tests hold a call, before it has done anything.
    pub fn reached(&self, _call: &str) {
        #[cfg(test)]
        self.gate.pass(_call);
    }
}

/// A name in a folder, and nothing that leads elsewhere.
pub(super) fn check_name(name: &[u8]) -> Res<()> {
    if name.is_empty() || name == b"." || name == b".." || name.iter().any(|b| b"/\0".contains(b)) {
        return Err(nfsstat3::NFS3ERR_INVAL);
    }
    if name.len() > 255 {
        return Err(nfsstat3::NFS3ERR_NAMETOOLONG);
    }
    Ok(())
}
