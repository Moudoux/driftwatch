//! The table behind file handles. A handle stands for a name in a folder and for the file that was there.

use std::collections::HashMap;
use std::sync::Arc;

use driftwatch_nfs::vfs::{FileHandle, FileHandleBytes};

/// Where the entry is in the table, and a random number that only this entry has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Handle {
    slot: u32,
    secret: u64,
}

impl FileHandle for Handle {
    fn len(&self) -> usize {
        12
    }

    fn as_bytes(&self) -> FileHandleBytes<'_> {
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&self.slot.to_le_bytes());
        bytes[4..].copy_from_slice(&self.secret.to_le_bytes());
        FileHandleBytes::from_bytes(&bytes).expect("12 bytes fit in a handle")
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (slot, secret) = bytes.split_first_chunk()?;
        Some(Self {
            slot: u32::from_le_bytes(*slot),
            secret: u64::from_le_bytes(secret.try_into().ok()?),
        })
    }
}

/// Which file it is, as long as it exists. File systems give the inode number of a deleted file to the next new one, ext4
/// at once, so the time it was created counts too. It is 0 where the file system has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub born: i64,
}

/// Where a handle leads: names from the folder's root, and the file that has to be there.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Place {
    pub folder: u16,
    pub path: Vec<u8>,
    pub identity: Identity,
}

const NONE: u32 = u32::MAX;

struct Entry {
    secret: u64,
    parent: Handle,
    name: Arc<[u8]>,
    identity: Identity,
    folder: u16,
    /// Changed since the last sync.
    changed: bool,
    /// Neighbours in the order of use.
    newer: u32,
    older: u32,
}

/// The entries in the order of their last use. An entry is never older than one below it, so the oldest has nothing below
/// it that is still in the table.
pub(super) struct Table {
    limit: usize,
    /// `None` is a free slot.
    slots: Vec<Option<Entry>>,
    free: Vec<u32>,
    names: HashMap<(u32, Arc<[u8]>), u32>,
    newest: u32,
    oldest: u32,
}

/// An entry that had to go to make room.
pub(super) struct Evicted {
    pub handle: Handle,
    pub changed: bool,
}

impl Table {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            slots: Vec::new(),
            free: Vec::new(),
            names: HashMap::new(),
            newest: NONE,
            oldest: NONE,
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    /// The handle of a folder's root. It is its own parent.
    pub fn insert_root(&mut self, folder: u16, identity: Identity) -> Handle {
        let handle = self.insert(None, [].into(), identity, folder);
        self.entry_mut(handle).expect("just inserted").parent = handle;
        handle
    }

    /// The handle for a name in `parent`, which is a new one if something else is there now. The old one stays: whether a
    /// handle is stale is decided when it is used, and what was seen here may be out of date. `None` if the parent is gone.
    pub fn handle(&mut self, parent: Handle, name: &[u8], identity: Identity) -> Option<Handle> {
        let folder = self.entry(parent)?.folder;
        let key = (parent.slot, Arc::from(name));
        if let Some(&slot) = self.names.get(&key)
            && let Some(entry) = &self.slots[slot as usize]
            && entry.parent == parent
            && entry.identity == identity
        {
            let handle = Handle {
                slot,
                secret: entry.secret,
            };
            self.touch(handle);
            return Some(handle);
        }
        let handle = self.insert(Some(parent), key.1, identity, folder);
        self.touch(parent);
        Some(handle)
    }

    /// Where a handle leads. `None` if it or a folder above it isn't in the table any more.
    pub fn place(&mut self, handle: Handle) -> Option<Place> {
        let entry = self.entry(handle)?;
        let (identity, folder) = (entry.identity, entry.folder);
        let (mut names, mut entry) = (Vec::new(), entry);
        let mut at = handle;
        while entry.parent != at {
            names.push(&*entry.name);
            at = entry.parent;
            entry = self.entry(at)?;
        }
        names.reverse();
        let path = names.join(&b'/');
        self.touch(handle);
        Some(Place {
            folder,
            path,
            identity,
        })
    }

    pub fn parent(&self, handle: Handle) -> Option<Handle> {
        Some(self.entry(handle)?.parent)
    }

    pub fn folder(&self, handle: Handle) -> Option<u16> {
        Some(self.entry(handle)?.folder)
    }

    /// Takes out what was removed from `parent`, if it is the same file.
    pub fn forget(&mut self, parent: Handle, name: &[u8], identity: Identity) -> Option<Handle> {
        let &slot = self.names.get(&(parent.slot, Arc::from(name)))?;
        let entry = self.slots[slot as usize].as_ref()?;
        if entry.parent != parent || entry.identity != identity {
            return None;
        }
        let handle = Handle {
            slot,
            secret: entry.secret,
        };
        self.remove(slot);
        Some(handle)
    }

    /// Follows a file to its new name. What is below a folder moves with it.
    pub fn rename(&mut self, from: (Handle, &[u8]), to: (Handle, &[u8]), identity: Identity) {
        let Some(&slot) = self.names.get(&(from.0.slot, Arc::from(from.1))) else {
            return;
        };
        let Some(entry) = &mut self.slots[slot as usize] else {
            return;
        };
        if entry.parent != from.0 || entry.identity != identity {
            return;
        }
        let name: Arc<[u8]> = Arc::from(to.1);
        entry.parent = to.0;
        entry.name = Arc::clone(&name);
        let handle = Handle {
            slot,
            secret: entry.secret,
        };
        self.names.remove(&(from.0.slot, Arc::from(from.1)));
        self.names.insert((to.0.slot, name), slot);
        self.touch(handle);
    }

    pub fn set_changed(&mut self, handle: Handle) {
        if let Some(entry) = self.entry_mut(handle) {
            entry.changed = true;
        }
    }

    /// The entries that changed since the last time.
    pub fn take_changed(&mut self) -> Vec<Handle> {
        let mut changed = Vec::new();
        for (slot, entry) in (0..).zip(&mut self.slots) {
            if let Some(entry) = entry
                && std::mem::take(&mut entry.changed)
            {
                let secret = entry.secret;
                changed.push(Handle { slot, secret });
            }
        }
        changed
    }

    /// Takes out the least used entry while there are too many, but no root and none that `is_busy`.
    pub fn evict(&mut self, is_busy: impl Fn(Handle) -> bool) -> Option<Evicted> {
        if self.len() <= self.limit {
            return None;
        }
        // There are few busy ones. If this doesn't find another, one of them has to go.
        for _ in 0..1024 {
            let handle = self.oldest_handle()?;
            if self.parent(handle) != Some(handle) && !is_busy(handle) {
                break;
            }
            self.touch(handle);
        }
        let handle = self.oldest_handle()?;
        let changed = self.entry(handle)?.changed;
        self.remove(handle.slot);
        Some(Evicted { handle, changed })
    }

    fn oldest_handle(&self) -> Option<Handle> {
        let slot = self.oldest;
        let secret = self.slots.get(slot as usize)?.as_ref()?.secret;
        Some(Handle { slot, secret })
    }

    fn entry(&self, handle: Handle) -> Option<&Entry> {
        let entry = self.slots.get(handle.slot as usize)?.as_ref()?;
        (entry.secret == handle.secret).then_some(entry)
    }

    fn entry_mut(&mut self, handle: Handle) -> Option<&mut Entry> {
        let entry = self.slots.get_mut(handle.slot as usize)?.as_mut()?;
        (entry.secret == handle.secret).then_some(entry)
    }

    fn insert(
        &mut self,
        parent: Option<Handle>,
        name: Arc<[u8]>,
        identity: Identity,
        folder: u16,
    ) -> Handle {
        let slot = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            u32::try_from(self.slots.len() - 1).expect("the limit is far below 2^32")
        });
        let handle = Handle {
            slot,
            secret: random(),
        };
        if let Some(parent) = parent {
            self.names.insert((parent.slot, Arc::clone(&name)), slot);
        }
        self.slots[slot as usize] = Some(Entry {
            secret: handle.secret,
            parent: parent.unwrap_or(handle),
            name,
            identity,
            folder,
            changed: false,
            newer: NONE,
            older: NONE,
        });
        self.link(slot);
        handle
    }

    fn remove(&mut self, slot: u32) {
        self.unlink(slot);
        let Some(entry) = self.slots[slot as usize].take() else {
            return;
        };
        self.free.push(slot);
        let key = (entry.parent.slot, entry.name);
        if self.names.get(&key) == Some(&slot) {
            self.names.remove(&key);
        }
    }

    /// Makes an entry the newest, and the folders above it newer still.
    fn touch(&mut self, handle: Handle) {
        let mut at = handle;
        while let Some(entry) = self.entry(at) {
            let parent = entry.parent;
            self.unlink(at.slot);
            self.link(at.slot);
            if parent == at {
                break;
            }
            at = parent;
        }
    }

    fn link(&mut self, slot: u32) {
        let older = self.newest;
        if let Some(entry) = &mut self.slots[slot as usize] {
            (entry.newer, entry.older) = (NONE, older);
        }
        match self.slots.get_mut(older as usize) {
            Some(Some(entry)) => entry.newer = slot,
            _ => self.oldest = slot,
        }
        self.newest = slot;
    }

    fn unlink(&mut self, slot: u32) {
        let Some(entry) = &self.slots[slot as usize] else {
            return;
        };
        let (newer, older) = (entry.newer, entry.older);
        match self.slots.get_mut(newer as usize) {
            Some(Some(entry)) => entry.older = older,
            _ => self.newest = older,
        }
        match self.slots.get_mut(older as usize) {
            Some(Some(entry)) => entry.newer = newer,
            _ => self.oldest = newer,
        }
    }
}

pub(super) fn random() -> u64 {
    getrandom::u64().expect("the system has random numbers")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(ino: u64) -> Identity {
        Identity {
            dev: 1,
            ino,
            born: 1,
        }
    }

    fn path(table: &mut Table, handle: Handle) -> Option<String> {
        let place = table.place(handle)?;
        Some(String::from_utf8(place.path).unwrap())
    }

    #[test]
    fn a_handle_survives_as_bytes() {
        let handle = Handle {
            slot: 7,
            secret: random(),
        };
        let bytes = handle.as_bytes();
        assert_eq!(Handle::from_bytes(bytes.as_ref()), Some(handle));
        assert_eq!(Handle::from_bytes(&bytes.as_ref()[1..]), None);
        assert_eq!(Handle::from_bytes(b""), None);
    }

    #[test]
    fn a_name_keeps_its_handle_while_the_file_is_the_same() {
        let mut table = Table::new(100);
        let root = table.insert_root(0, file(1));
        let old = table.handle(root, b"a", file(2)).unwrap();
        assert_eq!(table.handle(root, b"a", file(2)), Some(old));
        let new = table.handle(root, b"a", file(3)).unwrap();
        assert_ne!(new, old);
        // Same inode number, but created later.
        let born = Identity { born: 2, ..file(3) };
        assert_ne!(table.handle(root, b"a", born), Some(new));
        assert_eq!(table.place(old).unwrap().identity, file(2));
    }

    #[test]
    fn a_renamed_folder_takes_its_files_along() {
        let mut table = Table::new(100);
        let root = table.insert_root(0, file(1));
        let a = table.handle(root, b"a", file(2)).unwrap();
        let b = table.handle(root, b"b", file(3)).unwrap();
        let deep = table.handle(a, b"deep", file(4)).unwrap();
        assert_eq!(path(&mut table, deep).unwrap(), "a/deep");
        table.rename((root, b"a"), (b, b"c"), file(2));
        assert_eq!(path(&mut table, deep).unwrap(), "b/c/deep");
        assert_eq!(table.handle(b, b"c", file(2)), Some(a));
        // Without the folder, what was below it is stale.
        table.forget(b, b"c", file(2)).unwrap();
        assert_eq!(table.place(deep), None);
    }

    #[test]
    fn a_reused_slot_doesnt_answer_to_the_old_handle() {
        let mut table = Table::new(100);
        let root = table.insert_root(0, file(1));
        let dir = table.handle(root, b"dir", file(2)).unwrap();
        let below = table.handle(dir, b"x", file(3)).unwrap();
        table.forget(root, b"dir", file(2)).unwrap();
        let other = table.handle(root, b"other", file(4)).unwrap();
        assert_eq!(other.slot, dir.slot);
        assert_eq!(table.place(dir), None);
        assert_eq!(table.place(below), None);
        // Nor does a name below the old one.
        assert_ne!(table.handle(other, b"x", file(3)), Some(below));
    }

    #[test]
    fn keeps_at_most_a_million_handles() {
        const LIMIT: usize = super::super::MAX_HANDLES;
        assert_eq!(LIMIT, 1_000_000);
        let mut table = Table::new(LIMIT);
        let root = table.insert_root(0, file(1));
        let dir = table.handle(root, b"dir", file(2)).unwrap();
        let open = table.handle(dir, b"open", file(3)).unwrap();
        let first = table.handle(dir, b"first", file(4)).unwrap();
        let used = table.handle(dir, b"used", file(5)).unwrap();
        for ino in 6..=LIMIT as u64 {
            table.handle(dir, &ino.to_le_bytes(), file(ino)).unwrap();
            assert!(table.evict(|_| false).is_none());
        }
        assert_eq!(table.len(), LIMIT);
        assert!(table.place(used).is_some());
        table.handle(dir, b"one more", file(0)).unwrap();
        let gone = table.evict(|handle| handle == open).unwrap();
        // "open" is the oldest, but in use. The folder is older than both, and used with each of them.
        assert!(gone.handle == first && !gone.changed);
        assert!(table.evict(|_| false).is_none());
        assert_eq!(table.len(), LIMIT);
        assert_eq!(path(&mut table, open).unwrap(), "dir/open");
        assert_eq!(table.place(first), None);
        assert!(table.place(used).is_some());
        // The kernel looks it up again.
        assert!(table.handle(dir, b"first", file(4)).is_some());
    }

    #[test]
    fn using_a_file_keeps_the_folders_above_it() {
        let mut table = Table::new(10);
        let root = table.insert_root(0, file(1));
        let a = table.handle(root, b"a", file(2)).unwrap();
        let b = table.handle(a, b"b", file(3)).unwrap();
        let used = table.handle(b, b"used", file(4)).unwrap();
        for ino in 5..100 {
            table.handle(root, &[ino], file(ino.into())).unwrap();
            table.evict(|_| false);
            assert_eq!(path(&mut table, used).unwrap(), "a/b/used");
        }
    }

    #[test]
    fn a_root_is_never_evicted() {
        let mut table = Table::new(3);
        let roots = [0, 1].map(|folder| table.insert_root(folder, file(folder.into())));
        for ino in 2..20 {
            table.handle(roots[0], &[ino], file(ino.into())).unwrap();
            table.evict(|_| false);
        }
        assert_eq!(table.len(), 3);
        assert_eq!(table.place(roots[1]).unwrap().folder, 1);
    }

    #[test]
    fn eviction_ends_when_all_are_busy() {
        let mut table = Table::new(1);
        let root = table.insert_root(0, file(1));
        let a = table.handle(root, b"a", file(2)).unwrap();
        table.set_changed(a);
        let gone = table.evict(|_| true).unwrap();
        assert!(gone.changed);
        assert_eq!(table.len(), 1);
    }
}
