//! Where the job key comes from: the environment, or the file that `dw login` wrote.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use driftwatch_client::Client;

const VARIABLES: [&str; 2] = ["DRIFTWATCH_JOB_KEY", "DRIFTWATCH_JOB_KEY_FILE"];

/// The variable that goes before the stored key, if there is one.
pub fn in_environment() -> Option<&'static str> {
    let set = |name: &&str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
    VARIABLES.into_iter().find(set)
}

pub fn client() -> Result<Client, String> {
    if in_environment().is_some() {
        return Client::from_env().map_err(|e| e.to_string());
    }
    let none =
        || "no job key: run `dw login`, or set DRIFTWATCH_JOB_KEY or DRIFTWATCH_JOB_KEY_FILE";
    let path = path().ok_or_else(none)?;
    let key = read(&path)?.ok_or_else(none)?;
    Client::new(&key).map_err(|e| format!("{}: {e}", path.display()))
}

/// `None` without a home directory.
pub fn path() -> Option<PathBuf> {
    let absolute = |name| {
        let path = PathBuf::from(std::env::var_os(name)?);
        path.is_absolute().then_some(path)
    };
    let config = absolute("XDG_CONFIG_HOME").or_else(|| Some(absolute("HOME")?.join(".config")))?;
    Some(config.join("driftwatch/job-key"))
}

/// `None` if there is none.
fn read(path: &Path) -> Result<Option<String>, String> {
    let wrong = |e: io::Error| format!("read {}: {e}", path.display());
    let mut file = match File::open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        file => file.map_err(wrong)?,
    };
    if file.metadata().map_err(wrong)?.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "others may have read the job key: {} has to have mode 600. Better revoke the key and run `dw login` with a new one",
            path.display()
        ));
    }
    let mut key = String::new();
    file.read_to_string(&mut key).map_err(wrong)?;
    Ok(Some(key))
}

/// Replaces the stored key at once: nobody sees half of one, or one that others can read.
pub fn store(path: &Path, key: &str) -> io::Result<()> {
    let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    let new = folder.join(format!(".job-key.{}", std::process::id()));
    // Of a process that had the same id and was killed.
    let _ = fs::remove_file(&new);
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        // Whatever the umask is.
        file.set_permissions(Permissions::from_mode(0o600))?;
        writeln!(file, "{key}")?;
        file.sync_all()?;
        fs::rename(&new, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}
