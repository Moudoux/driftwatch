//! Descriptors of files that are in use, so that not every read and write opens its file again.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use super::table::Handle;

/// A small cache. A file that isn't in it is opened again by its path.
pub(super) struct OpenFiles {
    limit: usize,
    clock: u64,
    /// By handle and whether it is for writing, with its last use.
    files: HashMap<(Handle, bool), (Arc<OwnedFd>, u64)>,
}

impl OpenFiles {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            clock: 0,
            files: HashMap::new(),
        }
    }

    pub fn get(&mut self, handle: Handle, write: bool) -> Option<Arc<OwnedFd>> {
        let (file, used) = self.files.get_mut(&(handle, write))?;
        self.clock += 1;
        *used = self.clock;
        Some(Arc::clone(file))
    }

    pub fn insert(&mut self, handle: Handle, write: bool, file: &Arc<OwnedFd>) {
        if self.limit == 0 {
            return;
        }
        self.clock += 1;
        self.files
            .insert((handle, write), (Arc::clone(file), self.clock));
        if self.files.len() > self.limit
            && let Some((&oldest, _)) = self.files.iter().min_by_key(|(_, (_, used))| *used)
        {
            self.files.remove(&oldest);
        }
    }

    pub fn contains(&self, handle: Handle) -> bool {
        [false, true]
            .iter()
            .any(|&write| self.files.contains_key(&(handle, write)))
    }

    pub fn remove(&mut self, handle: Handle) {
        for write in [false, true] {
            self.files.remove(&(handle, write));
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.files.len()
    }
}
