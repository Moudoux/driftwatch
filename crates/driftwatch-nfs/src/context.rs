use std::sync::Arc;

use derive_where::derive_where;

use crate::answers::Answers;
use crate::vfs::NfsFileSystem;
use crate::vfs::handle::FileHandleConverter;

#[derive_where(Clone)]
pub(crate) struct RPCContext<T: NfsFileSystem> {
    pub(crate) vfs: Arc<T>,
    pub(crate) answers: Arc<Answers>,
    pub(crate) file_handle_converter: FileHandleConverter,
}
