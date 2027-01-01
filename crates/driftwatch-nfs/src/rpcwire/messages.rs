use std::io;
use std::num::NonZeroUsize;

use bytes::{Buf, BufMut, BytesMut};
use nfs3_types::rpc::RecordBuf;
use nfs3_types::xdr_codec::Decoder;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Size of the read-ahead buffer used for record markers and small records.
const READ_AHEAD_SIZE: usize = 64 * 1024;

/// Reads RPC records (RFC 5531 record marking) from a byte stream.
///
/// Every record is returned as a [`Decoder`] over its own buffer, without
/// fragment markers. Small
/// records are copied out of a read-ahead buffer; the bulk of large records is
/// read directly from the input into the record buffer.
#[derive(Debug)]
pub(crate) struct RpcRecordReader<R> {
    input: R,
    read_ahead: BytesMut,
    max_rpc_record_size: usize,
}

impl<R: AsyncRead + Unpin> RpcRecordReader<R> {
    pub(crate) fn new(input: R, max_rpc_record_size: Option<NonZeroUsize>) -> Self {
        Self {
            input,
            read_ahead: BytesMut::with_capacity(READ_AHEAD_SIZE),
            max_rpc_record_size: max_rpc_record_size.map_or(usize::MAX, NonZeroUsize::get),
        }
    }

    /// Reads an RPC record, returning `Ok(None)` only at EOF between records.
    ///
    /// A partial record, a record exceeding the configured payload limit, or a
    /// record with more than 256 fragments is an error.
    pub(crate) async fn read_record(&mut self) -> io::Result<Option<Decoder>> {
        if self.read_ahead.is_empty() && self.fill_read_ahead().await? == 0 {
            return Ok(None);
        }

        let mut record = RecordBuf::new(self.max_rpc_record_size);
        while !record.is_complete() {
            record.start_fragment(self.read_marker().await?)?;

            if let Some(mut buf) = record.buf_mut() {
                let buffered = buf.remaining_mut().min(self.read_ahead.len());
                buf.put_slice(&self.read_ahead[..buffered]);
                self.read_ahead.advance(buffered);
            }

            while let Some(mut buf) = record.buf_mut() {
                if self.input.read_buf(&mut buf).await? == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "incomplete RPC fragment payload",
                    ));
                }
            }
        }
        Ok(Some(record.into_decoder()))
    }

    async fn fill_read_ahead(&mut self) -> io::Result<usize> {
        self.read_ahead
            .reserve(READ_AHEAD_SIZE - self.read_ahead.len());
        self.input.read_buf(&mut self.read_ahead).await
    }

    async fn read_marker(&mut self) -> io::Result<[u8; 4]> {
        while self.read_ahead.len() < 4 {
            if self.fill_read_ahead().await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        let mut marker = [0; 4];
        self.read_ahead.copy_to_slice(&mut marker);
        Ok(marker)
    }
}
